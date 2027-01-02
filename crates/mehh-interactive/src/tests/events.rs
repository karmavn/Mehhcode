use crate::*;
use super::{ProviderEnvClearGuard, make_test_session, make_test_session_in, make_test_state, temp_dir};
use mehh_coding_agent::session::SessionManager;
use mehh_coding_agent::settings::Settings;
use mehh_ai::Model;
use mehh_ai::Usage;
use mehh_ai::UsageCost;

#[tokio::test]
async fn jobs_shell_detail_and_confirm_stop() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let cwd = temp_dir("jobs_shell");
    let session = make_test_session_in(cwd.clone());
    let mut state = make_test_state();
    let tools = mehh_tools::select_coding_tools_with_options(
        cwd, Some(&["bash".into()]), &[], session.tool_runtime_options(),
    ).unwrap();
    let cmd = if cfg!(windows) {
        "1..10 | ForEach-Object { Write-Output ('line' + $_) }; Write-Output 'ready'; [Console]::Out.Flush(); Start-Sleep -Seconds 20"
    } else {
        "for i in 1 2 3 4 5 6 7 8 9 10; do echo line$i; done; echo ready; sleep 20"
    };
    let parent = tokio_util::sync::CancellationToken::new();
    let run = tools[0].execute("call", serde_json::json!({"command":cmd}).as_object().unwrap().clone(),
        parent.clone(), None);
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => panic!("shell finished before stop: {result:?}"),
        _ = async {
            loop {
                if session.shell_jobs().active().iter().any(|j|
                    session.shell_jobs().tail(j.id).unwrap().contains("ready")) { break; }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        } => {}
    }
    apply_agent_event(&mut state, &AgentEvent::ToolExecutionStart {
        tool_call_id: "call".into(), tool_name: "bash".into(), args: Default::default(),
    });
    jobs::open(&mut state, &session);
    jobs::handle_key("enter", &session, &mut state);
    let tail_labels: Vec<&str> = state
        .selector
        .as_ref()
        .unwrap()
        .list
        .items
        .iter()
        .skip(2)
        .map(|i| i.label.as_str())
        .collect();
    assert!(!tail_labels.iter().any(|l| *l == "line1" || *l == "line2" || *l == "line3"), "{tail_labels:?}");
    let pos_l4 = tail_labels.iter().position(|l| *l == "line4").expect("line4 in tail");
    let pos_ready = tail_labels.iter().position(|l| *l == "ready").expect("ready in tail");
    assert!(pos_l4 < pos_ready, "tail must be oldest-of-8 first: {tail_labels:?}");
    jobs::handle_key("x", &session, &mut state);
    assert!(!session.shell_jobs().active()[0].stopping);
    jobs::handle_key("y", &session, &mut state);
    assert!(session.shell_jobs().active()[0].stopping);
    assert!(!parent.is_cancelled());
    // Stopping shells refuse further stop/promote actions.
    assert!(jobs::job_rows(&state, &session).iter().all(|r| !r.can_stop && !r.can_promote));
    jobs::handle_key("x", &session, &mut state);
    jobs::handle_key("b", &session, &mut state);
    assert!(matches!(state.jobs.view, jobs::View::List));
    let result = run.await.unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(result.details.unwrap()["cancelled"], true);
    assert!(session.shell_jobs().active().is_empty());
    // Unavailable/pending shells also refuse x/b.
    apply_agent_event(&mut state, &AgentEvent::ToolExecutionStart {
        tool_call_id: "orphan".into(), tool_name: "bash".into(), args: Default::default(),
    });
    jobs::refresh(&mut state, &session);
    assert!(jobs::job_rows(&state, &session).iter().all(|r| !r.can_stop && !r.can_promote));
    jobs::handle_key("x", &session, &mut state);
    jobs::handle_key("b", &session, &mut state);
    assert!(matches!(state.jobs.view, jobs::View::List));
}

#[tokio::test]
async fn jobs_busy_opens_without_model_request() {
    use crate::events::{BusySubmitOutcome, handle_busy_submit_or_notice};
    let mut session = make_test_session();
    let mut state = make_test_state();
    let old = state.jobs.stamp;
    crate::commands::finish_interactive_session_switch(&mut session, &mut state).await;
    let control = session.subagent_control();
    let _a = control.register("a".into(), "coding".into(), Default::default());
    let _b = control.register("b".into(), "review".into(), Default::default());
    let mut editor = Editor::new();
    editor.set_text("bản nháp đang gõ");
    let draft_before = editor.text();
    assert!(Keybindings::default_bindings().matches("alt+j", TuiAction::OpenJobs));
    let result = handle_busy_submit_or_notice("/jobs", false, true, false, &session, &mut state).await;
    assert_eq!(session.pending_steering_count(), 0);
    assert!(state.selector.is_some());
    assert_eq!(result, BusySubmitOutcome::Local);
    assert_eq!(editor.text(), draft_before);
    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    let start = AgentEvent::ToolExecutionStart {
        tool_call_id: "a".into(),
        tool_name: "bash".into(),
        args: Default::default(),
    };
    for late in [
        AgentSignal::Event(old, Box::new(start.clone())),
        AgentSignal::Finished(old, vec![]),
        AgentSignal::Failed(old, "late".into()),
    ] {
        assert!(matches!(handle_agent_signal_async(late, &mut session, &mut state, &tx).await,
            SignalOutcome::Continuing));
    }
    assert_eq!(jobs::job_rows(&state, &session).len(), 2);
    jobs::handle_key("down", &session, &mut state);
    apply_agent_event(&mut state, &start);
    jobs::refresh(&mut state, &session);
    assert_eq!(jobs::job_rows(&state, &session).len(), 3);
    // Empty steer enter gives a hint without sending; grapheme backspace removes whole cluster.
    jobs::handle_key("s", &session, &mut state);
    jobs::handle_key("enter", &session, &mut state);
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t.contains("Enter steering message first"))));
    for key in ["a", "e\u{0301}", "backspace"] {
        jobs::handle_key(key, &session, &mut state);
    }
    assert_eq!(state.selector.as_ref().unwrap().list.items[0].label, "Steer: a▏");
    jobs::handle_key("backspace", &session, &mut state);
    // Secret input is masked in View::Steer and blocked on enter.
    for ch in "sk-ant-123".chars() {
        jobs::handle_key(&ch.to_string(), &session, &mut state);
    }
    let masked_label = &state.selector.as_ref().unwrap().list.items[0].label;
    assert!(masked_label.contains("[sensitive input blocked]") && !masked_label.contains("sk-ant-123"), "{masked_label}");
    jobs::handle_key("enter", &session, &mut state);
    assert_eq!(_b.steering_queue.lock().unwrap().len(), 0);
    // Normal steering and stop confirmation (`agent/b` remains selected).
    for key in ["s", "a", "enter", "x"] {
        jobs::handle_key(key, &session, &mut state);
    }
    assert_eq!(_b.steering_queue.lock().unwrap().len(), 1);
    assert!(!_b.cancel.is_cancelled());
    jobs::handle_key("y", &session, &mut state);
    assert!(_b.cancel.is_cancelled());
    assert!(!_a.cancel.is_cancelled());
    assert_eq!(editor.text(), draft_before);
    for text in ["/follow-up /jobs", "/login"] {
        assert_eq!(
            handle_busy_submit_or_notice(text, false, true, false, &session, &mut state).await,
            BusySubmitOutcome::Rejected
        );
    }
    assert_eq!(session.pending_follow_up_count(), 0);
}

#[tokio::test]
async fn workflow_inspection_redacts_settings_and_ledger_cost_shown_once_in_tui() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    session.api_key = Some("SECRET_FIXTURE".into());
    session.configure_workflow(mehh_coding_agent::workflow::WorkflowConfig {
        base: mehh_coding_agent::workflow::Workflow::Adaptive,
        timeout_seconds: Some(12),
        max_output_tokens_per_call: Some(512),
        ..Default::default()
    });
    let meter = session.enable_bench_meter();
    meter.begin_call();
    meter.record_terminal(mehh_coding_agent::usage_ledger::CallKind::Main, &Usage::default(), false);
    for command in ["/workflow", "/session"] {
        assert_eq!(handle_slash_command(command, &mut session, &mut state, None).await, SlashCommandOutcome::Handled);
    }
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(text)
        if text.contains("Worker") && text.contains("512 tokens") && text.contains("12s") && text.contains('\n') && text.lines().count() >= 3)));
    let frame = render_interactive_frame(&state, &Editor::new(), &session, 120, 24);
    let full_plain = mehh_tui::strip_ansi(&frame.join("\n"));
    assert!(full_plain.contains("cost unknown") && !full_plain.contains("$0.0000"), "{full_plain}");
    // With Side Rail hidden, cost falls back to the footer row.
    state.side_rail_visible = false;
    let frame_no_rail = render_interactive_frame(&state, &Editor::new(), &session, 120, 24);
    let footer_no_rail = mehh_tui::strip_ansi(&frame_no_rail[23]);
    assert!(footer_no_rail.contains("cost unknown") && !footer_no_rail.contains("$0.0000"), "{footer_no_rail}");
    state.side_rail_visible = true;
    let mut lines = 0;
    for item in &state.items {
        if let TranscriptItem::System(text) = item {
            assert!(!text.contains("SECRET_FIXTURE"));
            if text.contains("Since opening this session") {
                assert!(text.contains("known unknown") && text.contains("unpriced calls 1") && text.contains("incomplete calls 1"));
                lines += 1;
            }
        }
    }
    assert_eq!(lines, 1);
    session.finish_session_switch().await;
    assert_eq!(session.cost_snapshot().unwrap(), Default::default());
    let frame_after = render_interactive_frame(&state, &Editor::new(), &session, 120, 24);
    let full_after = mehh_tui::strip_ansi(&frame_after.join("\n"));
    assert!(full_after.contains("$0.0000"), "{full_after}");
    state.side_rail_visible = false;
    let frame_after_no_rail = render_interactive_frame(&state, &Editor::new(), &session, 120, 24);
    let footer_after = mehh_tui::strip_ansi(&frame_after_no_rail[23]);
    assert!(footer_after.contains("$0.0000"), "{footer_after}");
}

#[test]
#[ignore = "ten-second input latency measurement"]
fn jobs_input_under_stream() {
    let session = make_test_session();
    let mut state = make_test_state();
    state.is_busy = true;
    let mut editor = Editor::new();
    let partial = mehh_ai::faux_assistant_message("");
    apply_agent_event(&mut state, &AgentEvent::MessageStart {
        message: Message::Assistant(partial.clone()),
    });
    let start = std::time::Instant::now();
    let mut latency = Vec::new();
    let mut expected = String::new();
    for i in 0..1000 {
        std::thread::sleep(std::time::Duration::from_millis(i * 10).saturating_sub(start.elapsed()));
        apply_agent_event(&mut state, &AgentEvent::MessageUpdate {
            message: partial.clone(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0, delta: "đang chạy ".into(), partial: partial.clone(),
            },
        });
        if i % 33 == 0 && latency.len() < 30 {
            let then = std::time::Instant::now();
            editor.insert_text("ế");
            expected.push('ế');
            let frame = render_interactive_frame(&state, &editor, &session, 100, 30);
            latency.push(then.elapsed().as_micros());
            assert_eq!(editor.text(), expected);
            assert!(frame.join("\n").contains(&expected));
        }
    }
    latency.sort_unstable();
    assert_eq!(latency.len(), 30);
    println!("jobs input p95 {} us", latency[28]);
}

#[tokio::test]
async fn queue_cancel_by_identity() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    session.steer("same");
    session.steer("same");
    let entries: Vec<u64> = session
        .steering_queue
        .lock()
        .unwrap()
        .entries()
        .map(|e| e.id)
        .collect();
    let (id, second_id) = (entries[0], entries[1]);
    for _ in 0..2 {
        let cmd = format!("/queue   cancel   #{id}");
        assert_eq!(handle_slash_command(&cmd, &mut session, &mut state, None).await, SlashCommandOutcome::Handled);
        assert_eq!(session.pending_steering_count(), 1);
    }
    // Drained first, cancel second reports no longer queued.
    session.steering_queue.lock().unwrap().clear();
    let drained_cmd = format!("/queue cancel {second_id}");
    assert_eq!(handle_slash_command(&drained_cmd, &mut session, &mut state, None).await, SlashCommandOutcome::Handled);
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t)
        if t.contains(&format!("Input #{second_id} is no longer queued")))));
    // Follow-up queue listing and cancellation.
    session.follow_up("later");
    let fu_id = session.follow_up_queue.lock().unwrap().entries().next().unwrap().id;
    assert_eq!(handle_slash_command("/queue", &mut session, &mut state, None).await, SlashCommandOutcome::Handled);
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t.contains("After turn"))));
    let fu_cancel = format!("/queue cancel #{fu_id}");
    assert_eq!(handle_slash_command(&fu_cancel, &mut session, &mut state, None).await, SlashCommandOutcome::Handled);
    assert_eq!(session.pending_follow_up_count(), 0);
}

#[tokio::test]
async fn denial_guidance_escape_empty_sensitive_and_paste() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let mut editor = Editor::new();
    let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
    state.pending_approval = Some(PendingApproval {
        tool_name: "bash".into(), args: serde_json::Map::new(),
        reason: "test".into(), preview: Some("echo hi".into()), reply_tx,
    });
    state.selector = Some(Selector {
        kind: SelectorKind::ToolApproval,
        list: SelectList::new(vec![
            SelectItem::new("allow_once", "Allow once (y/Enter)"),
            SelectItem::new("deny", "Deny (n/Esc)"),
        ], 4),
        settings_list: None,
    });
    state.approval_first_rendered_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(2));
    let kb = Keybindings::default_bindings();

    // Typing + grapheme backspace + Escape returns to selector without denying.
    for key in ["g", "n", "o", "e\u{0301}", "backspace"] {
        crate::events::handle_tool_approval_key(key, &kb, &mut session, &mut state).await;
    }
    assert_eq!(state.denial_guidance.as_deref(), Some("no"));
    assert!(!crate::events::handle_tool_approval_key("escape", &kb, &mut session, &mut state).await);
    assert!(state.denial_guidance.is_none());
    assert!(state.has_tool_approval());
    assert!(matches!(reply_rx.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));

    // Empty Enter and paste both give hints and keep approval open.
    crate::events::handle_tool_approval_key("g", &kb, &mut session, &mut state).await;
    crate::events::handle_tool_approval_key("enter", &kb, &mut session, &mut state).await;
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t.contains("Enter denial guidance first"))));
    assert!(crate::events::handle_interactive_paste("ignored paste", &session, &mut state, &mut editor));
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t.contains("Paste is disabled in denial guidance"))));
    assert_eq!(state.denial_guidance.as_deref(), Some(""));

    // Sensitive guidance is blocked with zero session rules created.
    for ch in "sk-ant-secret123".chars() {
        crate::events::handle_tool_approval_key(&ch.to_string(), &kb, &mut session, &mut state).await;
    }
    crate::events::handle_tool_approval_key("enter", &kb, &mut session, &mut state).await;
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t.contains("Sensitive input was not sent"))));
    assert!(state.has_tool_approval());
    assert!(session.inspection_manager.try_snapshot_session_rules().is_empty());
    assert!(matches!(reply_rx.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));

    // Ctrl+C still clears guidance and denies.
    assert!(crate::events::handle_tool_approval_key("ctrl+c", &kb, &mut session, &mut state).await);
    assert!(state.denial_guidance.is_none());
    assert!(!reply_rx.await.unwrap());
    assert!(session.inspection_manager.try_snapshot_session_rules().is_empty());
}

#[tokio::test]
async fn jobs_pasted_sticky_clear_notice_usage_and_case_insensitive() {
    use crate::events::{BusySubmitOutcome, handle_busy_submit_or_notice, handle_interactive_paste, sync_jobs_pasted};
    let mut session = make_test_session();
    let mut state = make_test_state();
    let mut editor = Editor::new();

    // Pasted flag clears when editor becomes empty.
    assert!(handle_interactive_paste("/jobs", &session, &mut state, &mut editor));
    assert!(state.jobs.pasted);
    editor.clear();
    sync_jobs_pasted(&mut state, &editor);
    assert!(!state.jobs.pasted);

    // Case-insensitive busy /JOBS opens modal.
    assert_eq!(
        handle_busy_submit_or_notice("/JOBS", false, true, false, &session, &mut state).await,
        BusySubmitOutcome::Local
    );
    assert!(jobs::is_open(&state));
    jobs::handle_key("escape", &session, &mut state);

    // Busy pasted /JOBS and /QUEUE emit rejection notices.
    state.jobs.pasted = true;
    assert_eq!(
        handle_busy_submit_or_notice("/JOBS", false, true, false, &session, &mut state).await,
        BusySubmitOutcome::Rejected
    );
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t.contains("Pasted /jobs is ignored"))));
    state.jobs.pasted = true;
    assert_eq!(
        handle_busy_submit_or_notice("/QUEUE", false, true, false, &session, &mut state).await,
        BusySubmitOutcome::Rejected
    );
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t.contains("Pasted /queue is ignored"))));

    // Clearing pasted state restores normal /jobs handling; unexpected args print Usage: /jobs
    // both busy and idle; idle paste clears sticky flag with notice.
    state.jobs.pasted = false;
    assert_eq!(
        handle_busy_submit_or_notice("/jobs extra", false, true, false, &session, &mut state).await,
        BusySubmitOutcome::Local
    );
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t == "Usage: /jobs")));
    state.clear_items();
    assert_eq!(handle_slash_command("/jobs extra", &mut session, &mut state, None).await, SlashCommandOutcome::Handled);
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t == "Usage: /jobs")));
    state.jobs.pasted = true;
    assert_eq!(handle_slash_command("/jobs", &mut session, &mut state, None).await, SlashCommandOutcome::Handled);
    assert!(!state.jobs.pasted);
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t.contains("Pasted /jobs is ignored"))));
}

#[tokio::test]
async fn pasted_jobs_and_queue_stay_sticky_across_rejected_resubmit() {
    use crate::events::{BusySubmitOutcome, handle_busy_submit_or_notice, handle_interactive_paste, sync_jobs_pasted};
    let session = make_test_session();
    let mut state = make_test_state();
    let mut editor = Editor::new();

    for (cmd, needle) in [("/jobs", "Pasted /jobs is ignored"), ("/queue", "Pasted /queue is ignored")] {
        state.clear_items();
        editor.clear();
        sync_jobs_pasted(&mut state, &editor);
        assert!(handle_interactive_paste(cmd, &session, &mut state, &mut editor));
        assert!(state.jobs.pasted);

        assert_eq!(
            handle_busy_submit_or_notice(cmd, false, true, false, &session, &mut state).await,
            BusySubmitOutcome::Rejected
        );
        assert!(state.jobs.pasted, "{cmd} must stay marked pasted after rejection");
        // Simulate events/mod.rs restoring submitted text on BusySubmitOutcome::Rejected and pressing Enter again.
        editor.set_text(cmd);
        assert_eq!(
            handle_busy_submit_or_notice(cmd, false, false, false, &session, &mut state).await,
            BusySubmitOutcome::Rejected
        );
        assert!(state.jobs.pasted, "{cmd} second Enter must still be rejected as pasted");
        let notices = state.items.iter().filter(|item| {
            matches!(item, TranscriptItem::System(t) if t.contains(needle))
        }).count();
        assert_eq!(notices, 2, "{cmd}: expected two rejection notices");

        editor.clear();
        sync_jobs_pasted(&mut state, &editor);
        assert!(!state.jobs.pasted);
    }

    // Background-busy rejection preserves pasted flag across editor restore as well.
    state.jobs.pasted = true;
    assert_eq!(
        handle_busy_submit_or_notice("hello", false, false, true, &session, &mut state).await,
        BusySubmitOutcome::Rejected
    );
    assert!(state.jobs.pasted);

    // Idle Alt+Enter (force_follow_up == true) preserves sticky pasted flag for /jobs and /queue.
    for cmd in ["/jobs", "/queue"] {
        state.clear_items();
        editor.clear();
        sync_jobs_pasted(&mut state, &editor);
        assert!(handle_interactive_paste(cmd, &session, &mut state, &mut editor));
        assert!(state.jobs.pasted);
        assert_eq!(
            handle_busy_submit_or_notice(cmd, true, false, false, &session, &mut state).await,
            BusySubmitOutcome::NotBusy
        );
        assert!(state.jobs.pasted, "{cmd} must stay marked pasted after idle Alt+Enter");
    }
}

#[tokio::test]
async fn denial_guidance_records_queue_preview_label() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    state.pending_approval = Some(PendingApproval {
        tool_name: "bash".into(), args: serde_json::Map::new(),
        reason: "test".into(), preview: None, reply_tx,
    });
    state.approval_first_rendered_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(2));
    let kb = Keybindings::default_bindings();
    let long_guidance = format!("use read-only command {}", "x".repeat(80));
    crate::events::handle_tool_approval_key("g", &kb, &mut session, &mut state).await;
    for ch in long_guidance.chars() {
        crate::events::handle_tool_approval_key(&ch.to_string(), &kb, &mut session, &mut state).await;
    }
    assert!(crate::events::handle_tool_approval_key("enter", &kb, &mut session, &mut state).await);
    assert!(!reply_rx.await.unwrap());
    let queued = crate::commands::queue_command(&session, None);
    assert!(queued.contains("use read-only command") && queued.contains('…'), "{queued}");
    assert_eq!(crate::events::format_modal_input_tail("Steer: ", "hello", 0), "");
}

#[tokio::test]
async fn overflow_compacted_drops_stale_turn_stamp() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let stale_stamp = state.jobs.stamp;
    state.jobs.advance_turn();
    let items_before = state.items.len();
    let entries_before = session.session().entries().len();
    let api_key_before = session.api_key.clone();

    let outcome = handle_agent_signal_async(
        AgentSignal::OverflowCompacted(Box::new(crate::events::OverflowCompactedPayload {
            stamp: stale_stamp,
            original_messages: Vec::new(),
            prep: Some(("entry-1".to_string(), 100)),
            result: Ok("stale summary".to_string()),
            cancelled: false,
            prefix_persisted: false,
            refreshed_api_key: Some(("faux".to_string(), Some("stale-key".to_string()))),
            revoked_providers: Vec::new(),
        })),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;
    assert_eq!(outcome, SignalOutcome::Continuing);
    assert_eq!(state.items.len(), items_before);
    assert_eq!(session.session().entries().len(), entries_before);
    assert_eq!(session.api_key, api_key_before);
}

#[tokio::test]
async fn jobs_ineligible_shell_blocks_promote_and_shows_foreground_fallback() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let cwd = temp_dir("jobs_ineligible_promote");
    let mut session = make_test_session_in(cwd.clone());
    session.trusted = false;
    let mut state = make_test_state();
    let tools = mehh_tools::select_coding_tools_with_options(
        cwd.clone(), Some(&["bash".into()]), &[], session.tool_runtime_options(),
    ).unwrap();
    let cmd = if cfg!(windows) {
        "Write-Output 'ready'; [Console]::Out.Flush(); Start-Sleep -Seconds 20"
    } else {
        "echo ready; sleep 20"
    };
    let parent = tokio_util::sync::CancellationToken::new();
    struct CleanupGuard {
        dir: std::path::PathBuf,
        cancel: tokio_util::sync::CancellationToken,
    }
    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            self.cancel.cancel();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    let _cleanup = CleanupGuard {
        dir: cwd.clone(),
        cancel: parent.clone(),
    };
    let run = tools[0].execute("call", serde_json::json!({"command":cmd}).as_object().unwrap().clone(),
        parent, None);
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => panic!("shell finished early: {result:?}"),
        _ = async {
            loop {
                if !session.shell_jobs().active().is_empty() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        } => {}
    }

    // Active foreground shell not present in state.jobs.shells remains visible without leading middot.
    jobs::open(&mut state, &session);
    let fallback_item = state
        .selector
        .as_ref()
        .unwrap()
        .list
        .items
        .iter()
        .find(|i| i.id.starts_with("shell/"))
        .expect("foreground shell visible via fallback loop");
    let fallback_desc = fallback_item.description.as_deref().unwrap_or("");
    assert!(fallback_desc.starts_with("running · shell/"), "{fallback_desc}");
    assert!(!fallback_desc.starts_with(" · "), "{fallback_desc}");

    // Track shell and verify ineligible session disables can_promote, blocks 'b', and rejects forced 'y'.
    apply_agent_event(&mut state, &AgentEvent::ToolExecutionStart {
        tool_call_id: "call".into(), tool_name: "bash".into(), args: Default::default(),
    });
    jobs::refresh(&mut state, &session);
    let row = jobs::job_rows(&state, &session).into_iter().next().expect("tracked shell row");
    assert!(row.can_stop && !row.can_promote);
    jobs::handle_key("b", &session, &mut state);
    assert!(matches!(state.jobs.view, jobs::View::List));
    state.jobs.view = jobs::View::Promote(row.key);
    jobs::handle_key("y", &session, &mut state);
    assert!(matches!(state.jobs.view, jobs::View::List));
    assert!(state.items.iter().any(|item| matches!(item, TranscriptItem::System(t) if t.contains("Foreground only."))));
    assert!(!session.shell_jobs().active()[0].background);

    session.shell_jobs().cancel_all();
    let _ = run.await;
    drop(_cleanup);
}

#[tokio::test]
async fn queue_deny_with_guidance_is_not_approval() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    state.pending_approval = Some(PendingApproval {
        tool_name: "bash".into(), args: serde_json::Map::new(),
        reason: "test".into(), preview: None, reply_tx,
    });
    state.approval_first_rendered_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(2));
    let kb = Keybindings::default_bindings();
    for key in ["g", "t", "r", "y", "enter"] {
        crate::events::handle_tool_approval_key(key, &kb, &mut session, &mut state).await;
    }
    assert!(!reply_rx.await.unwrap());
    assert_eq!(session.pending_steering_count(), 1);
}

#[test]
fn interrupt_key_denies_pending_tool_approval() {
    let bindings = Keybindings::default_bindings();
    let decision = tool_approval_decision("ctrl+c", &bindings, Some("allow_once"))
        .expect("interrupt must deny a pending tool approval");
    assert!(!decision.allow, "interrupt must not allow the tool");
    assert!(!decision.persist_rule && !decision.session_rule);

    let mut custom = Keybindings::default_bindings();
    custom.set_bindings(TuiAction::Interrupt, vec!["ctrl+q".to_string()]);
    let decision = tool_approval_decision("ctrl+q", &custom, Some("allow_once"))
        .expect("a configured interrupt binding must deny a pending tool approval");
    assert!(!decision.allow);

    // Normal approval keys must keep their behavior.
    let allow = tool_approval_decision("y", &bindings, Some("deny"))
        .expect("y must still allow");
    assert!(allow.allow);
}

#[tokio::test]
async fn overflow_retry_resends_expanded_file_blocks() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let _keepalive = agent_tx.clone();

    let marker = "EXPANDED_DIFF_MARKER_9F2A";
    let expanded = format!("review <file name=\"large.diff\">{marker}</file>");
    let blocks = vec![UserContentBlock::Text(mehh_ai::TextContent {
        text: expanded.clone(),
        text_signature: None,
    })];

    // The first turn was submitted as `review @large.diff`, but the prompt
    // actually sent contained the expanded file content.
    state.last_prompt_text = Some("review @large.diff".to_string());
    state.last_prompt_content = Some((Arc::from(expanded.as_str()), Arc::from(blocks)));
    state.overflow_retry_streak = 1;

    let outcome = handle_agent_signal_async(
        AgentSignal::OverflowCompacted(Box::new(crate::events::OverflowCompactedPayload {
            stamp: state.jobs.stamp,
            original_messages: Vec::new(),
            prep: Some(("entry-1".to_string(), 100)),
            result: Ok("summary".to_string()),
            cancelled: false,
            prefix_persisted: false,
            refreshed_api_key: None,
            revoked_providers: Vec::new(),
        })),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;
    assert_eq!(outcome, SignalOutcome::RetryStarted);

    let mut finished = None;
    while let Some(sig) = agent_rx.recv().await {
        if let AgentSignal::Finished(_, messages) = sig {
            finished = Some(messages);
            break;
        }
    }
    let retry_messages = finished.expect("retry turn must finish");
    let sent_text = retry_messages
        .iter()
        .find_map(|m| match m {
            Message::User(u) => match &u.content {
                UserContent::Text(t) => Some(t.clone()),
                UserContent::Blocks(bs) => bs.iter().find_map(|b| match b {
                    UserContentBlock::Text(t) => Some(t.text.clone()),
                    _ => None,
                }),
            },
            _ => None,
        })
        .expect("retry turn must carry a user message");
    assert!(
        sent_text.contains(marker),
        "overflow retry must resend expanded @file content, got: {sent_text}"
    );
}

#[test]
fn test_permission_rule_status_reports_save_failure() {
    let saved = Ok::<(), anyhow::Error>(());
    let bash_rule = mehh_coding_agent::permissions::PermissionRule {
        tool_name: "bash".into(),
        arg_prefix: Some("cargo test".into()),
        path_glob: None,
        action: mehh_coding_agent::permissions::PermissionAction::AlwaysAllow,
    };
    assert_eq!(
        permission_rule_status_message(true, "bash", Some(&saved), Some(&bash_rule)),
        "Rule added: allow 'bash' (arg_prefix: 'cargo test')"
    );
    assert_eq!(
        permission_rule_status_message(false, "bash", None, Some(&bash_rule)),
        "Session rule added: allow 'bash' (arg_prefix: 'cargo test')"
    );

    let failed = permission_rule_status_message(
        true,
        "bash",
        Some(&Err::<(), anyhow::Error>(anyhow::anyhow!("disk full"))),
        None,
    );
    assert!(
        failed.contains("Could not save rule") && failed.contains("disk full"),
        "failed save must be reported, got: {failed}"
    );
    assert!(
        !failed.contains("Rule added"),
        "failed save must not claim success: {failed}"
    );
}

#[tokio::test]
async fn test_tree_slash_accepts_summarize_flag_from_rest() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let first = session
        .session_mut()
        .append_message(Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("first".to_string()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    session
        .session_mut()
        .append_message(Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("second".to_string()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    let outcome = handle_slash_command(
        &format!("/tree {first} --summarize"),
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert_eq!(
        outcome,
        SlashCommandOutcome::StartTreeNavigate {
            entry_id: first.clone(),
        }
    );

    let (old_leaf_id, entries) = session
        .prepare_tree_navigation_summary(&first)
        .expect("prepare summary")
        .expect("abandoned branch has user message");
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = crate::events::start_tree_navigation(
        &session,
        state.active_fg_op_gen,
        first.clone(),
        old_leaf_id,
        entries,
        None,
        &agent_tx,
    );
    let sig = agent_rx.recv().await.expect("TreeNavigated signal");
    drop(handle);
    let sig_outcome = handle_agent_signal_async(sig, &mut session, &mut state, &agent_tx).await;
    assert_eq!(sig_outcome, SignalOutcome::BackgroundEnded);
    assert!(state.items.iter().any(|item| matches!(
        item,
        TranscriptItem::System(text) if text.contains("with branch summary")
    )));
}

#[tokio::test]
async fn test_started_turn_streams_events_and_persists_messages() {
    let mut session = make_test_session();
    let mut state = make_test_state();

    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let _keepalive = agent_tx.clone();

    start_turn(&session, &mut state, "hello there", Vec::new(), &agent_tx);
    assert!(state.is_busy);

    // The UI loop keeps receiving events while the turn runs in the background.
    let mut finished: Option<Vec<Message>> = None;
    while let Some(sig) = agent_rx.recv().await {
        match sig {
            AgentSignal::Event(_, ev) => apply_agent_event(&mut state, &ev),
            AgentSignal::Finished(_, messages) => {
                finished = Some(messages);
                break;
            }
            AgentSignal::Failed(_, message) => {
                panic!("the agent turn failed unexpectedly: {message}");
            }
            _ => {}
        }
    }

    let messages = finished.expect("the turn finished");
    session.finish_prompt(&messages).unwrap();

    assert_eq!(messages.len(), 2);
    assert_eq!(session.session().entries().len(), 2);
    assert!(matches!(
        state.items.last(),
        Some(TranscriptItem::Assistant { text, .. }) if text.contains("faux default response")
    ));
}

#[test]
fn test_rebuild_transcript_items_maps_messages() {
    let mut session = make_test_session();
    session
        .session_mut()
        .append_message(Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("hello".to_string()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    session
        .session_mut()
        .append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            "hi there",
        )))
        .unwrap();

    let items = rebuild_transcript_items(&session);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0], TranscriptItem::User("hello".to_string()));
    assert_eq!(
        items[1],
        TranscriptItem::Assistant {
            thinking: String::new(),
            text: "hi there".to_string(),
        }
    );
}

#[test]
fn test_sync_mcp_tools_preserves_multi_paragraph_custom_prompt() {
    let mut session = make_test_session();
    session.set_custom_system_prompt(
        Some("First paragraph.\n\nSecond paragraph.".to_string()),
        Some("Append line.".to_string()),
    );
    sync_mcp_tools(&mut session, Vec::new());
    assert!(session
        .system_prompt
        .contains("First paragraph.\n\nSecond paragraph."));
    assert!(session.system_prompt.contains("Append line."));
}

#[test]
fn test_update_autocomplete_with_cwd_completes_and_replaces_at_file() {
    let dir = std::env::temp_dir().join(format!("mehh_ic_at_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src").join("alpha.rs"), "fn a() {}").unwrap();

    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();
    for ch in "inspect @src/al".chars() {
        let _ = editor.handle_editor_key(&ch.to_string(), &kb);
    }
    let text = editor.text();
    update_autocomplete_with_cwd(&mut editor, &text, &dir);

    let popup = editor.autocomplete.as_ref().expect("@file popup");
    assert!(popup.items.iter().any(|it| it.id == "@src/alpha.rs"));

    let _ = editor.handle_editor_key("tab", &kb);
    assert_eq!(editor.text(), "inspect @src/alpha.rs");

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn test_interactive_surfaces_errors_and_retries_context_overflow() {
    let dir = crate::TempTestDir::new("ic_overflow");
    let mut sm = SessionManager::in_memory(dir.path());
    for i in 0..4 {
        sm.append_message(Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text(format!(
                "prior prompt {i}: {}",
                "data ".repeat(800)
            )),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
        sm.append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            format!("prior reply {i}: {}", "reply ".repeat(800)),
        )))
        .unwrap();
    }

    let faux = Arc::new(mehh_ai::FauxProvider::with_responses(vec![
        mehh_ai::AssistantMessage {
            content: Vec::new(),
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-model".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            error_message: Some("prompt is too long: exceeded context length".to_string()),
            timestamp: mehh_ai::now_ms(),
        },
        mehh_ai::faux_assistant_message("## Goal\nCompacted summary."),
        mehh_ai::faux_assistant_message("Recovered in interactive!"),
    ]));

    let mut model = mehh_ai::faux_model();
    model.context_window = 200_000;
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model,
        faux,
        sm,
        Settings::default(),
        false,
    );
    let mut state = make_test_state();

    // Direct MessageEnd error event surfaces as TranscriptItem::System
    let err_ast = mehh_ai::AssistantMessage {
        content: Vec::new(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "faux-model".to_string(),
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Error,
        error_message: Some("invalid api key".to_string()),
        timestamp: mehh_ai::now_ms(),
    };
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageEnd {
            message: Message::Assistant(err_ast),
        },
    );
    assert!(matches!(
        state.items.last(),
        Some(TranscriptItem::System(s)) if s.contains("invalid api key")
    ));

    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let _keepalive = agent_tx.clone();
    state.last_prompt_text = Some("continue".to_string());
    state.overflow_retry_streak = 0;
    start_turn(&session, &mut state, "continue", Vec::new(), &agent_tx);

    while let Some(sig) = agent_rx.recv().await {
        if matches!(
            handle_agent_signal_async(sig, &mut session, &mut state, &agent_tx).await,
            SignalOutcome::TurnEnded
        ) {
            break;
        }
    }

    assert!(session
        .session()
        .entries()
        .iter()
        .any(|e| { matches!(e.kind, SessionEntryKind::Compaction { .. }) }));
    assert!(state.items.iter().any(|it| matches!(
        it,
        TranscriptItem::Assistant { text, .. } if text.contains("Recovered in interactive!")
    )));
}

#[tokio::test]
async fn slash_name_session_hotkeys_scoped_models_export_import() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("interactive_slash");
    let home = dir.path().join("home");
    let ws = home.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let _home = crate::HomeGuard::enter(&home, &_env_lock);
    let mut session = make_test_session_in(ws.clone());
    let mut state = InteractiveState::new(vec![], &session.settings);

    // Test /name Demo
    handle_slash_command("/name Demo Session", &mut session, &mut state, None).await;
    assert!(state
        .items
        .iter()
        .any(|it| matches!(it, TranscriptItem::System(s) if s.contains("Demo Session"))));
    assert!(session.session().entries().iter().any(|e| matches!(&e.kind, SessionEntryKind::SessionInfo { name: Some(n) } if n == "Demo Session")));

    // Test /name without args reads current name
    handle_slash_command("/name", &mut session, &mut state, None).await;
    assert!(state.items.iter().any(|it| matches!(it, TranscriptItem::System(s) if s.contains("Session name: 'Demo Session'"))));

    // Test /session
    handle_slash_command("/session", &mut session, &mut state, None).await;
    assert!(state.items.iter().any(
        |it| matches!(it, TranscriptItem::System(s) if s.contains("Estimated Context Tokens:"))
    ));

    // Test /hotkeys
    handle_slash_command("/hotkeys", &mut session, &mut state, None).await;
    assert!(state
        .items
        .iter()
        .any(|it| matches!(it, TranscriptItem::System(s) if s.contains("Keyboard Shortcuts"))));

    // Test /scoped-models
    handle_slash_command("/scoped-models", &mut session, &mut state, None).await;
    handle_slash_command(
        "/scoped-models faux/faux-model",
        &mut session,
        &mut state,
        None,
    )
    .await;

    // Test /copy with assistant message
    session
        .session_mut()
        .append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            "Hello from assistant",
        )))
        .unwrap();
    handle_slash_command("/copy", &mut session, &mut state, None).await;
    assert!(state.items.iter().any(|it| matches!(it, TranscriptItem::System(s) if s.contains("Copied message to clipboard"))));

    // Test /reload
    handle_slash_command("/reload", &mut session, &mut state, None).await;
    assert!(state
        .items
        .iter()
        .any(|it| matches!(it, TranscriptItem::System(s) if s.contains("Reloaded settings"))));

    // Test /export and /import
    let export_file = ws.join("exported_session.jsonl");
    let export_arg = export_file.to_string_lossy().to_string();
    handle_slash_command(
        &format!("/export {export_arg}"),
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert!(export_file.exists());

    // Create a new session and import the exported file
    session.session_mut().new_session().unwrap();
    assert_eq!(session.session().entries().len(), 0);

    handle_slash_command(
        &format!("/import {export_arg}"),
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert!(!session.session().entries().is_empty());
}

#[tokio::test]
async fn test_slash_command_hotkeys_reflects_configured_keybindings() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    state
        .keybindings
        .set_bindings(TuiAction::Submit, vec!["ctrl+enter".to_string()]);

    handle_slash_command("/hotkeys", &mut session, &mut state, None).await;

    let last_system_msg = state
        .items
        .iter()
        .rev()
        .find_map(|it| match it {
            TranscriptItem::System(s) => Some(s.as_str()),
            _ => None,
        })
        .expect("must have system message from /hotkeys");

    assert!(
        last_system_msg.contains("ctrl+enter"),
        "hotkeys must reflect configured bindings: {last_system_msg}"
    );
    assert!(last_system_msg.contains("Submit prompt"));
}

#[tokio::test]
async fn mid_turn_overflow_failure_persists_only_trailing_error_without_duplicating_prefix() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();

    let user = Message::User(mehh_ai::UserMessage {
        content: UserContent::Text("run tool".to_string()),
        timestamp: 1,
    });
    let assistant_call = Message::Assistant(mehh_ai::AssistantMessage {
        content: vec![AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
            id: "call_1".to_string(),
            name: "read".to_string(),
            arguments: serde_json::Map::new(),
            arguments_error: None,
            thought_signature: None,
        })],
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "test-model".to_string(),
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
        error_message: None,
        timestamp: 2,
    });
    let tool_res = Message::ToolResult(mehh_ai::ToolResultMessage {
        tool_call_id: "call_1".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: "file body".to_string(),
            text_signature: None,
        })],
        details: None,
        is_error: false,
        timestamp: 3,
        duration_ms: None,
        usage: None,
    });
    let overflow_err = Message::Assistant(mehh_ai::AssistantMessage {
        content: vec![AssistantContentBlock::Text(mehh_ai::TextContent {
            text: String::new(),
            text_signature: None,
        })],
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "test-model".to_string(),
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Error,
        error_message: Some("context length exceeded".to_string()),
        timestamp: 4,
    });

    let prefix = vec![user.clone(), assistant_call.clone(), tool_res.clone()];
    session.finish_prompt(&prefix).unwrap();
    let entries_before = session.session().entries().len();
    assert_eq!(entries_before, 3);

    let full_messages = vec![user, assistant_call, tool_res, overflow_err];
    let outcome = handle_agent_signal_async(
        AgentSignal::OverflowCompacted(Box::new(crate::events::OverflowCompactedPayload {
            stamp: state.jobs.stamp,
            original_messages: full_messages,
            prep: Some(("e1".to_string(), 1000)),
            result: Err("compaction failed".to_string()),
            cancelled: false,
            prefix_persisted: true,
            refreshed_api_key: None,
            revoked_providers: Vec::new(),
        })),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;
    assert_eq!(outcome, SignalOutcome::TurnEnded);
    assert_eq!(
        session.session().entries().len(),
        entries_before + 1,
        "prefix must not be persisted twice on compaction failure"
    );
    assert!(
        state
            .last_turn_error
            .as_deref()
            .is_some_and(|e| e.contains("context length exceeded")),
        "overflow error must still surface in state: {:?}",
        state.last_turn_error
    );
}

#[test]
fn scroll_up_anchored_preserves_nonzero_offset_when_anchor_exceeds_max_scroll() {
    let mut state = make_test_state();
    state.scroll_offset = 1;
    state.scroll_anchor.store(20, std::sync::atomic::Ordering::Relaxed);

    // Simulates turn end where loader disappears and max_scroll shrinks from 21 to 20.
    scroll_up_anchored(&mut state, 1, 20);

    assert!(
        state.scroll_offset >= 1,
        "scroll_up_anchored must keep offset >= 1 so render preserves anchor, got {}",
        state.scroll_offset
    );
    assert_eq!(
        state.scroll_offset + state.scroll_anchor.load(std::sync::atomic::Ordering::Relaxed),
        20
    );
}

#[tokio::test]
async fn settings_filter_selection_uses_settings_list_to_avoid_desync() {
    let dir = temp_dir("mehh_settings_filter_sync");
    let settings_file = dir.join("settings.json");

    let mut session = make_test_session();
    let mut state = make_test_state();
    state.settings_file = Some(settings_file.clone());
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();

    let kb = Keybindings::default_bindings();
    handle_slash_command("/settings", &mut session, &mut state, None).await;

    // "chat" appears in permission_mode's values (not in its label/description when current is auto)
    for ch in ["c", "h", "a", "t"] {
        handle_non_approval_selector_key(ch, &kb, &mut session, &mut state, &agent_tx).await;
    }
    assert_eq!(
        crate::settings_selected_id(state.selector.as_ref().unwrap()).as_deref(),
        Some("permission_mode")
    );

    // Pressing Enter cycles permission_mode rather than failing or toggling a stale row
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
    assert_ne!(
        session.settings.permission_mode,
        Some(mehh_coding_agent::tool_inspection::PermissionMode::Auto)
    );
    let persisted = SettingsManager::load_file(&settings_file).unwrap();
    assert_eq!(persisted.permission_mode, session.settings.permission_mode);

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn settings_left_right_cycles_syncs_mode_and_escape_clears_filter_first() {
    let dir = temp_dir("mehh_settings_keys");
    let settings_file = dir.join("settings.json");

    let mut session = make_test_session();
    session
        .inspection_manager
        .set_mode(mehh_coding_agent::tool_inspection::PermissionMode::SmartApprove)
        .await;
    let mut state = make_test_state();
    state.settings_file = Some(settings_file.clone());
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let kb = Keybindings::default_bindings();

    handle_slash_command("/settings", &mut session, &mut state, None).await;
    // Right cycles monotonically forward: SmartApprove -> Auto (showing global auto warning)
    handle_non_approval_selector_key("right", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(
        session.inspection_manager.mode().await,
        mehh_coding_agent::tool_inspection::PermissionMode::Auto
    );
    let auto_banner = state
        .selector
        .as_ref()
        .unwrap()
        .settings_list
        .as_ref()
        .unwrap()
        .status_message
        .clone();
    assert!(
        matches!(&auto_banner, Some((msg, false)) if msg.contains("auto") && msg.contains("no approval prompts")),
        "expected global auto warning, got {auto_banner:?}"
    );
    // Left cycles monotonically toward stricter modes: Auto -> SmartApprove -> Approve -> Chat
    handle_non_approval_selector_key("left", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(
        session.inspection_manager.mode().await,
        mehh_coding_agent::tool_inspection::PermissionMode::SmartApprove
    );
    handle_non_approval_selector_key("left", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(
        session.inspection_manager.mode().await,
        mehh_coding_agent::tool_inspection::PermissionMode::Approve
    );
    handle_non_approval_selector_key("left", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(
        session.inspection_manager.mode().await,
        mehh_coding_agent::tool_inspection::PermissionMode::Chat
    );
    let sl = state
        .selector
        .as_ref()
        .unwrap()
        .settings_list
        .as_ref()
        .unwrap();
    assert!(
        matches!(&sl.status_message, Some((msg, false)) if msg.contains("Saved:")),
        "expected inline saved banner, got {:?}",
        sl.status_message
    );

    // Typing a filter then pressing Esc once clears filter without closing modal; second Esc closes it.
    handle_non_approval_selector_key("t", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(state.selector.as_ref().unwrap().list.filter, "t");
    handle_non_approval_selector_key("escape", &kb, &mut session, &mut state, &agent_tx).await;
    assert!(state.selector.is_some());
    assert_eq!(state.selector.as_ref().unwrap().list.filter, "");
    handle_non_approval_selector_key("escape", &kb, &mut session, &mut state, &agent_tx).await;
    assert!(state.selector.is_none());

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn settings_command_supports_filter_and_direct_key_value_aliases() {
    let dir = temp_dir("mehh_settings_args");
    let settings_file = dir.join("settings.json");

    let mut session = make_test_session();
    let mut state = make_test_state();
    state.settings_file = Some(settings_file.clone());

    // 1 arg opens /settings pre-filtered
    handle_slash_command("/settings compact", &mut session, &mut state, None).await;
    let sel = state.selector.take().expect("filtered settings modal");
    assert_eq!(sel.kind, SelectorKind::Settings);
    assert_eq!(sel.list.filter, "compact");
    assert_eq!(
        sel.settings_list
            .unwrap()
            .selected_item()
            .map(|i| i.id.as_str()),
        Some("auto_compact")
    );

    // 2 args with friendly aliases update runtime and persist
    handle_slash_command("/settings compact off", &mut session, &mut state, None).await;
    handle_slash_command("/settings mode chat", &mut session, &mut state, None).await;
    handle_slash_command(
        "/settings thinking_blocks hide",
        &mut session,
        &mut state,
        None,
    )
    .await;

    assert_eq!(session.settings.auto_compact, Some(false));
    assert_eq!(
        session.inspection_manager.mode().await,
        mehh_coding_agent::tool_inspection::PermissionMode::Chat
    );
    assert_eq!(session.settings.hide_thinking_block, Some(true));

    let persisted = SettingsManager::load_file(&settings_file).unwrap();
    assert_eq!(persisted.auto_compact, Some(false));
    assert_eq!(
        persisted.permission_mode,
        Some(mehh_coding_agent::tool_inspection::PermissionMode::Chat)
    );
    assert_eq!(persisted.hide_thinking_block, Some(true));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn mode_thinking_theme_pickers_preselect_and_preview_live() {
    let dir = temp_dir("mehh_pickers");
    let settings_file = dir.join("settings.json");

    let mut session = make_test_session();
    let mut state = make_test_state();
    state.settings_file = Some(settings_file.clone());
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let kb = Keybindings::default_bindings();

    // /mode opens picker and applies selection
    handle_slash_command("/mode", &mut session, &mut state, None).await;
    assert_eq!(
        state.selector.as_ref().map(|s| s.kind),
        Some(SelectorKind::Mode)
    );
    while state
        .selector
        .as_ref()
        .unwrap()
        .list
        .selected_item()
        .map(|i| i.id.as_str())
        != Some("chat")
    {
        handle_non_approval_selector_key("down", &kb, &mut session, &mut state, &agent_tx).await;
    }
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
    assert!(state.selector.is_none());
    assert_eq!(
        session.inspection_manager.mode().await,
        mehh_coding_agent::tool_inspection::PermissionMode::Chat
    );

    // /thinking high applies session-only level without overwriting persisted settings default
    handle_slash_command("/thinking high", &mut session, &mut state, None).await;
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::High));
    assert_eq!(session.settings.default_thinking_level, None);
    handle_slash_command("/thinking", &mut session, &mut state, None).await;
    let t_sel = state.selector.take().expect("thinking picker");
    assert_eq!(t_sel.kind, SelectorKind::Thinking);
    assert_eq!(t_sel.list.selected_item().unwrap().id, "high");

    // /theme opens picker, previews on navigation, reverts on Esc, persists on Enter
    assert_eq!(state.theme.name, "dark");
    handle_slash_command("/theme", &mut session, &mut state, None).await;
    assert_eq!(
        state.selector.as_ref().map(|s| s.kind),
        Some(SelectorKind::Theme)
    );
    handle_non_approval_selector_key("down", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(state.theme.name, "light", "down must live-preview light theme");
    handle_non_approval_selector_key("escape", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(state.theme.name, "dark", "escape must revert live preview");

    handle_slash_command("/theme", &mut session, &mut state, None).await;
    handle_non_approval_selector_key("down", &kb, &mut session, &mut state, &agent_tx).await;
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(state.theme.name, "light");
    let persisted = SettingsManager::load_file(&settings_file).unwrap();
    assert_eq!(persisted.theme.as_deref(), Some("light"));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn slash_and_argument_autocomplete_suggestions() {
    let dir = temp_dir("mehh_ac_args");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src").join("alpha.rs"), "fn a() {}").unwrap();

    let mut session = make_test_session();
    session
        .inspection_manager
        .set_mode(mehh_coding_agent::tool_inspection::PermissionMode::SmartApprove)
        .await;
    session.settings.permission_mode = Some(mehh_coding_agent::tool_inspection::PermissionMode::SmartApprove);
    let mut editor = Editor::new();

    // Fuzzy slash match: "/perm" surfaces "/mode" via description match
    editor.set_text("/perm");
    crate::update_autocomplete_with_context(&mut editor, "/perm", &dir, Some(&session), Some("dark"));
    let ac = editor.autocomplete.as_ref().expect("fuzzy slash popup");
    assert!(ac.items.iter().any(|i| i.id == "/mode"), "{:?}", ac.items);

    // Argument completion for /mode shows options and marks current
    editor.set_text("/mode ");
    crate::update_autocomplete_with_context(&mut editor, "/mode ", &dir, Some(&session), Some("dark"));
    let ac = editor.autocomplete.as_ref().expect("/mode args");
    assert_eq!(ac.items.len(), 4);
    assert!(ac
        .items
        .iter()
        .any(|i| i.id == "smart_approve" && i.description.as_deref().unwrap_or("").contains("(current)")));
    assert_eq!(editor.autocomplete_replace_start, Some(6));

    // Exact /mode argument closes popup so Enter submits immediately
    editor.set_text("/mode chat");
    crate::update_autocomplete_with_context(&mut editor, "/mode chat", &dir, Some(&session), Some("dark"));
    assert!(editor.autocomplete.is_none());

    // /settings key then value completion
    editor.set_text("/settings th");
    crate::update_autocomplete_with_context(&mut editor, "/settings th", &dir, Some(&session), Some("dark"));
    let ac = editor.autocomplete.as_ref().expect("/settings key");
    assert!(ac.items.iter().any(|i| i.id == "theme "));
    let kb = Keybindings::default_bindings();
    let _ = editor.handle_editor_key("tab", &kb);
    assert_eq!(editor.text(), "/settings theme ");

    let cur = editor.text();
    crate::update_autocomplete_with_context(&mut editor, &cur, &dir, Some(&session), Some("dark"));
    let ac = editor.autocomplete.as_ref().expect("/settings theme values");
    assert!(ac.items.iter().any(|i| i.id == "dark"));
    assert!(ac.items.iter().any(|i| i.id == "light"));

    // Non-option commands still fall through to @file completion
    editor.set_text("/follow-up @src/al");
    crate::update_autocomplete_with_context(&mut editor, "/follow-up @src/al", &dir, Some(&session), Some("dark"));
    let ac = editor.autocomplete.as_ref().expect("@file after /follow-up");
    assert!(ac.items.iter().any(|i| i.id == "@src/alpha.rs"));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn settings_frame_fits_60x20_and_80x24() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    handle_slash_command("/settings", &mut session, &mut state, None).await;
    if let Some(ref mut sl) = state.selector.as_mut().unwrap().settings_list {
        sl.set_status("Saved: Permission mode → smart_approve", false);
    }
    let editor = Editor::new();

    for (w, h) in [(60, 20), (80, 24)] {
        let frame = render_interactive_frame(&state, &editor, &session, w, h);
        assert_eq!(frame.len(), h, "frame must match terminal height {h}");
        for line in &frame {
            let clean = mehh_tui::strip_ansi(line);
            assert!(
                mehh_tui::visible_width(&clean) <= w,
                "line exceeded width {w}: {clean}"
            );
        }
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(plain.contains("Settings"), "{plain}");
        assert!(plain.contains("Type to filter"), "{plain}");
        assert!(plain.contains("Options:"), "{plain}");
        assert!(plain.contains("Esc Close"), "{plain}");
    }
}

#[tokio::test]
async fn help_command_documents_every_builtin_command() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    handle_slash_command("/help", &mut session, &mut state, None).await;
    let help = match state.items.last() {
        Some(TranscriptItem::System(text)) => text.as_str(),
        other => panic!("expected /help system message, got {other:?}"),
    };
    for cmd in builtin_slash_commands() {
        assert!(
            help.contains(&cmd.id),
            "/help missing built-in command {}",
            cmd.id
        );
    }
}

#[tokio::test]
async fn settings_60x20_lower_rows_with_status_and_scroll_preserve_borders() {
    let dir = temp_dir("mehh_settings_60x20_borders");
    let settings_file = dir.join("settings.json");

    let mut session = make_test_session();
    let mut state = make_test_state();
    state.settings_file = Some(settings_file);
    state.push_item(TranscriptItem::System("Turn 1".to_string()));
    state.scroll_offset = 1;
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let kb = Keybindings::default_bindings();

    handle_slash_command("/settings", &mut session, &mut state, None).await;
    for _ in 0..5 {
        handle_non_approval_selector_key("down", &kb, &mut session, &mut state, &agent_tx).await;
    }
    assert_eq!(
        crate::settings_selected_id(state.selector.as_ref().unwrap()).as_deref(),
        Some("steering_mode")
    );
    handle_non_approval_selector_key("right", &kb, &mut session, &mut state, &agent_tx).await;

    let editor = Editor::new();
    for (w, h) in [(60, 20), (80, 24)] {
        let frame = render_interactive_frame(&state, &editor, &session, w, h);
        assert_eq!(frame.len(), h, "frame must match terminal height {h}");
        for line in &frame {
            let clean = mehh_tui::strip_ansi(line);
            assert!(
                mehh_tui::visible_width(&clean) <= w,
                "line exceeded width {w}: {clean}"
            );
        }
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(plain.contains("╭"), "top border deleted at {w}x{h}:\n{plain}");
        assert!(plain.contains("╰"), "bottom border deleted at {w}x{h}:\n{plain}");
        assert!(plain.contains("Saved:"), "{plain}");
        assert!(plain.contains("Mid-turn messages"), "{plain}");
    }

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn settings_thinking_blocks_polarity_matches_key_name() {
    let dir = temp_dir("mehh_thinking_blocks_polarity");
    let settings_file = dir.join("settings.json");

    let mut session = make_test_session();
    let mut state = make_test_state();
    state.settings_file = Some(settings_file.clone());

    handle_slash_command("/settings thinking_blocks off", &mut session, &mut state, None).await;
    assert_eq!(session.settings.hide_thinking_block, Some(true));
    assert!(matches!(
        state.items.last(),
        Some(TranscriptItem::System(msg)) if msg.contains("Thinking blocks → hide")
    ));

    handle_slash_command("/settings thinking_blocks on", &mut session, &mut state, None).await;
    assert_eq!(session.settings.hide_thinking_block, Some(false));
    assert!(matches!(
        state.items.last(),
        Some(TranscriptItem::System(msg)) if msg.contains("Thinking blocks → show")
    ));
    assert_eq!(
        SettingsManager::load_file(&settings_file)
            .unwrap()
            .hide_thinking_block,
        Some(false)
    );

    handle_slash_command("/settings hide_thinking_block true", &mut session, &mut state, None).await;
    assert_eq!(session.settings.hide_thinking_block, Some(true));
    handle_slash_command("/settings hide_thinking_block false", &mut session, &mut state, None).await;
    assert_eq!(session.settings.hide_thinking_block, Some(false));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn settings_space_in_nonempty_filter_does_not_mutate_setting() {
    let dir = temp_dir("mehh_settings_filter_space");
    let settings_file = dir.join("settings.json");

    let mut session = make_test_session();
    session
        .inspection_manager
        .set_mode(mehh_coding_agent::tool_inspection::PermissionMode::SmartApprove)
        .await;
    let mut state = make_test_state();
    state.settings_file = Some(settings_file.clone());
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let kb = Keybindings::default_bindings();

    handle_slash_command("/settings", &mut session, &mut state, None).await;
    for key in ["p", "e", "r", "m", "i", "s", "s", "i", "o", "n", " ", "m", "o", "d", "e"] {
        handle_non_approval_selector_key(key, &kb, &mut session, &mut state, &agent_tx).await;
    }

    let sel = state.selector.as_ref().unwrap();
    assert_eq!(sel.list.filter, "permission mode");
    assert_eq!(
        crate::settings_selected_id(sel).as_deref(),
        Some("permission_mode")
    );
    assert!(sel.settings_list.as_ref().unwrap().status_message.is_none());
    assert_eq!(
        session.inspection_manager.mode().await,
        mehh_coding_agent::tool_inspection::PermissionMode::SmartApprove
    );
    assert!(!settings_file.exists());

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn settings_cycling_filtered_by_value_keeps_cursor_on_same_setting() {
    let dir = temp_dir("mehh_settings_filter_value_stability");
    let settings_file = dir.join("settings.json");

    let mut session = make_test_session();
    session.settings.steering_mode = Some(QueueMode::All);
    session.settings.follow_up_mode = Some(QueueMode::OneAtATime);
    let mut state = make_test_state();
    state.settings_file = Some(settings_file);
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let kb = Keybindings::default_bindings();

    handle_slash_command("/settings all", &mut session, &mut state, None).await;
    for _ in 0..7 {
        if crate::settings_selected_id(state.selector.as_ref().unwrap()).as_deref()
            == Some("steering_mode")
        {
            break;
        }
        handle_non_approval_selector_key("down", &kb, &mut session, &mut state, &agent_tx).await;
    }
    assert_eq!(
        crate::settings_selected_id(state.selector.as_ref().unwrap()).as_deref(),
        Some("steering_mode")
    );

    handle_non_approval_selector_key("right", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(session.settings.steering_mode, Some(QueueMode::OneAtATime));
    assert_eq!(
        crate::settings_selected_id(state.selector.as_ref().unwrap()).as_deref(),
        Some("steering_mode")
    );

    handle_non_approval_selector_key("left", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(session.settings.steering_mode, Some(QueueMode::All));
    assert_eq!(
        crate::settings_selected_id(state.selector.as_ref().unwrap()).as_deref(),
        Some("steering_mode")
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn selector_empty_filter_enter_stays_open_and_ctrl_c_reverts_theme() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let kb = Keybindings::default_bindings();

    handle_slash_command("/theme", &mut session, &mut state, None).await;
    handle_non_approval_selector_key("down", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(state.theme.name, "light");

    for ch in ["z", "z", "z"] {
        handle_non_approval_selector_key(ch, &kb, &mut session, &mut state, &agent_tx).await;
    }
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
    assert!(
        state.selector.is_some(),
        "Enter on empty filter must keep modal open"
    );
    assert!(state.theme_preview_restore.is_some());

    handle_non_approval_selector_key("ctrl+c", &kb, &mut session, &mut state, &agent_tx).await;
    assert!(state.selector.is_none());
    assert_eq!(state.theme.name, "dark");
    assert!(state.theme_preview_restore.is_none());

    // Custom Interrupt binding dismisses /settings cleanly
    let mut custom_kb = Keybindings::default_bindings();
    custom_kb.set_bindings(TuiAction::Interrupt, vec!["ctrl+q".to_string()]);
    handle_slash_command("/settings", &mut session, &mut state, None).await;
    assert!(state.selector.is_some());
    handle_non_approval_selector_key("ctrl+q", &custom_kb, &mut session, &mut state, &agent_tx).await;
    assert!(state.selector.is_none());
}

#[tokio::test]
async fn settings_non_mutating_open_extended_thinking_and_narrow_empty_filter() {
    let mut session = make_test_session();
    assert_eq!(session.settings.permission_mode, None);
    let mut state = make_test_state();
    let editor = Editor::new();

    // Header badge matches live Auto permission mode without mutating session.settings
    let initial = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 80, 24).join("\n"));
    assert!(initial.contains("[auto]"), "{initial}");

    // Opening /settings + closing must not mutate session.settings
    handle_slash_command("/settings", &mut session, &mut state, None).await;
    state.selector = None;
    assert_eq!(session.settings.permission_mode, None);

    // Extended thinking level xhigh is preselected in /thinking and available in /settings
    session.set_thinking_level(Some(ThinkingLevel::Xhigh));
    handle_slash_command("/thinking", &mut session, &mut state, None).await;
    let t_sel = state.selector.take().unwrap();
    assert_eq!(t_sel.list.selected_item().unwrap().id, "xhigh");
    assert!(t_sel.list.selected_item().unwrap().label.contains("(current)"));
    handle_slash_command("/settings", &mut session, &mut state, None).await;
    let s_sel = state.selector.as_ref().unwrap();
    let item = s_sel
        .settings_list
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|i| i.id == "default_thinking_level")
        .unwrap();
    assert_eq!(item.current_value, "xhigh");
    assert!(item.values.contains(&"xhigh".to_string()));

    // Empty-filter recovery text does not clip key names at 60x20
    let kb = Keybindings::default_bindings();
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    for ch in ["z", "z", "z"] {
        handle_non_approval_selector_key(ch, &kb, &mut session, &mut state, &agent_tx).await;
    }
    let s_plain = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 60, 20).join("\n"));
    assert!(s_plain.contains("Esc to clear"), "{s_plain}");
    assert!(s_plain.contains("Esc Clear filter"), "{s_plain}");

    handle_slash_command("/mode", &mut session, &mut state, None).await;
    for ch in ["z", "z", "z"] {
        handle_non_approval_selector_key(ch, &kb, &mut session, &mut state, &agent_tx).await;
    }
    let m_plain = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 60, 20).join("\n"));
    assert!(m_plain.contains("Esc to clear"), "{m_plain}");
    assert!(m_plain.contains("Esc Clear filter"), "{m_plain}");

    // Custom theme preselection prefers session.settings.theme over fallback state.theme.name
    session.settings.theme = Some("custom-nord".to_string());
    state.theme = mehh_tui::Theme::dark();
    handle_slash_command("/theme", &mut session, &mut state, None).await;
    let theme_sel = state.selector.as_ref().unwrap();
    let selected_theme = theme_sel.list.selected_item().unwrap();
    assert_eq!(selected_theme.id, "custom-nord");
    assert!(
        selected_theme.label.contains("(current)"),
        "expected custom-nord marked current instead of dark: {}",
        selected_theme.label
    );
    state.selector = None;
    state.theme_preview_restore = None;
}

#[test]
fn autocomplete_handles_settings_aliases_multiline_midline_and_theme_stem() {
    let dir = temp_dir("mehh_ac_edge_cases");
    let session = make_test_session();
    let mut editor = Editor::new();

    // Alias queries in /settings <query> close popup so Enter submits directly
    for input in ["/settings compact", "/settings mode", "/settings chat"] {
        editor.set_text(input);
        crate::update_autocomplete_with_context(&mut editor, input, &dir, Some(&session), Some("dark"));
        assert!(
            editor.autocomplete.is_none(),
            "expected no popup blocking submit for '{input}'"
        );
    }

    // Multiline and mid-line cursor do not trigger slash command completion
    editor.set_text("/th\nnext line");
    let ml_text = editor.text();
    crate::update_autocomplete_with_context(&mut editor, &ml_text, &dir, Some(&session), Some("dark"));
    assert!(editor.autocomplete.is_none());

    editor.set_text("/theme");
    editor.cursor_col = 3;
    crate::update_autocomplete_with_context(&mut editor, "/theme", &dir, Some(&session), Some("dark"));
    assert!(editor.autocomplete.is_none());

    // /logout options do not reuse /login OAuth instructions
    editor.set_text("/logout ");
    crate::update_autocomplete_with_context(&mut editor, "/logout ", &dir, Some(&session), Some("dark"));
    let logout_ac = editor.autocomplete.as_ref().unwrap();
    assert!(logout_ac
        .items
        .iter()
        .all(|i| i.description.as_deref() == Some("Remove stored credential")));

    // Custom theme filename passed as current_theme marks itself as (current)
    editor.set_text("/theme ");
    crate::update_autocomplete_with_context(&mut editor, "/theme ", &dir, Some(&session), Some("custom-nord"));
    let theme_ac = editor.autocomplete.as_ref().unwrap();
    assert!(theme_ac
        .items
        .iter()
        .any(|i| i.id == "custom-nord" && i.description.as_deref().unwrap_or("").contains("(current)")));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn test_tool_execution_start_summarizes_web_fetch_url() {
    let mut state = make_test_state();
    let mut args = serde_json::Map::new();
    args.insert(
        "url".to_string(),
        serde_json::Value::String("https://docs.rs/reqwest".to_string()),
    );
    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionStart {
            tool_call_id: "wf_1".to_string(),
            tool_name: "web_fetch".to_string(),
            args,
        },
    );
    assert!(matches!(
        state.items.last(),
        Some(TranscriptItem::ToolCall {
            name,
            args_summary,
            ..
        }) if name == "web_fetch" && args_summary == "https://docs.rs/reqwest"
    ));
}

#[tokio::test]
async fn test_model_hides_unconnected_providers_and_opens_connect_when_empty() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _env_clear = ProviderEnvClearGuard::clear_all();

    let dir = crate::TempTestDir::new("tui_connected_models");
    let home = dir.path().join("home");
    let ws = home.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let _home = crate::HomeGuard::enter(&home, &_env_lock);
    let auth_file = dir.path().join("auth.json");
    let models_file = dir.path().join("models.json");
    let disc_file = dir.path().join("discovered-models.json");
    let settings_file = dir.path().join("settings.json");

    let reg = mehh_coding_agent::models_config::ModelRegistry::builtin_only();
    let claude = reg.resolve("anthropic", Some("claude-sonnet-5-5")).unwrap();
    let mut session = AgentSession::new_with_trust(
        ws.clone(),
        claude,
        Arc::new(mehh_ai::FauxProvider::new()),
        SessionManager::in_memory(&ws),
        Settings::default(),
        false,
    );
    let mut state = InteractiveState::new(Vec::new(), &session.settings);
    state.auth_file = Some(auth_file.clone());
    state.models_file = Some(models_file);
    state.discovered_models_file = Some(disc_file.clone());
    state.settings_file = Some(settings_file);

    let base_connected = mehh_coding_agent::auth::list_connected_providers(Some(&auth_file), &reg).unwrap();
    assert!(
        base_connected.is_empty(),
        "expected clean isolated environment with 0 connected providers, got: {base_connected:?}"
    );
    handle_slash_command("/model", &mut session, &mut state, None).await;
    assert_eq!(
        state.selector.as_ref().map(|s| s.kind),
        Some(SelectorKind::Login),
        "/model with 0 connected providers should open Connect Provider modal"
    );

    handle_slash_command(
        "/login openrouter sk-or-test-key",
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert_eq!(state.pending_model_refresh.as_deref(), Some("openrouter"));

    mehh_coding_agent::models_config::save_discovered_provider_models(
        "openrouter",
        &[
            Model {
                id: "anthropic/claude-opus-4.6".to_string(),
                name: "Claude Opus 4.6".to_string(),
                api: "openai-completions".to_string(),
                provider: "openrouter".to_string(),
                base_url: "https://openrouter.ai/api/v1".to_string(),
                reasoning: true,
                context_window: 200_000,
                ..Default::default()
            },
            Model {
                id: "meta-llama/llama-3.3-70b".to_string(),
                name: "Llama 3.3 70B".to_string(),
                api: "openai-completions".to_string(),
                provider: "openrouter".to_string(),
                base_url: "https://openrouter.ai/api/v1".to_string(),
                reasoning: false,
                context_window: 131_072,
                ..Default::default()
            },
        ],
        Some(&disc_file),
    )
    .unwrap();

    state.selector = None;
    handle_slash_command("/model", &mut session, &mut state, None).await;
    let sel = state.selector.as_ref().expect("/model should open Model selector");
    assert_eq!(sel.kind, SelectorKind::Model);
    let ids: Vec<&str> = sel.list.items.iter().map(|i| i.id.as_str()).collect();
    assert!(ids.contains(&"openrouter/anthropic/claude-opus-4.6"));
    assert!(ids.contains(&"openrouter/meta-llama/llama-3.3-70b"));
    assert!(ids.contains(&"__action:refresh_models"));
    assert!(ids.contains(&"__action:connect_provider"));
    assert!(
        !ids.contains(&"groq/llama-3.3-70b-versatile"),
        "unconnected providers must be excluded from /model: {ids:?}"
    );
}

#[tokio::test]
async fn test_connect_masked_input_paste_isolation_and_custom_provider() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _env_clear = ProviderEnvClearGuard::clear_all();

    let dir = crate::TempTestDir::new("tui_connect_input");
    let home = dir.path().join("home");
    let _home = crate::HomeGuard::enter(&home, &_env_lock);
    let auth_file = dir.path().join("auth.json");
    let models_file = dir.path().join("models.json");
    let disc_file = dir.path().join("discovered-models.json");
    let settings_file = dir.path().join("settings.json");

    let mut session = make_test_session_in(home.join("ws"));
    let mut state = InteractiveState::new(Vec::new(), &session.settings);
    state.auth_file = Some(auth_file.clone());
    state.models_file = Some(models_file.clone());
    state.discovered_models_file = Some(disc_file);
    state.settings_file = Some(settings_file);

    let kb = Keybindings::default_bindings();
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let editor = Editor::new();

    handle_slash_command("/connect", &mut session, &mut state, None).await;
    let anthropic_pos = state
        .selector
        .as_ref()
        .unwrap()
        .list
        .items
        .iter()
        .position(|i| i.id == "anthropic")
        .unwrap();
    state.selector.as_mut().unwrap().list.selected = anthropic_pos;
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(
        state.selector.as_ref().map(|s| s.kind),
        Some(SelectorKind::ConnectInput)
    );

    assert!(handle_connect_input_paste("sk-ant-SecretPaste\n", &mut state));
    assert!(editor.is_empty());
    let frame = render_interactive_frame(&state, &editor, &session, 80, 24).join("\n");
    let plain = mehh_tui::ansi::strip_ansi(&frame);
    assert!(plain.contains("••••••••"), "API key should render masked");
    assert!(!plain.contains("sk-ant-SecretPaste"));

    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
    assert_eq!(
        mehh_coding_agent::auth::resolve_api_key("anthropic", None, Some(&auth_file)).as_deref(),
        Some("sk-ant-SecretPaste")
    );

    state.selector = None;
    handle_slash_command("/connect", &mut session, &mut state, None).await;
    let custom_pos = state
        .selector
        .as_ref()
        .unwrap()
        .list
        .items
        .iter()
        .position(|i| i.id == "__custom__")
        .unwrap();
    state.selector.as_mut().unwrap().list.selected = custom_pos;
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
    assert!(handle_connect_input_paste("ollama", &mut state));
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;

    assert!(handle_connect_input_paste("http://169.254.169.254/v1", &mut state));
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
    assert!(state.connect_input.as_ref().and_then(|c| c.error.as_ref()).is_some());

    handle_non_approval_selector_key("ctrl+u", &kb, &mut session, &mut state, &agent_tx).await;
    assert!(handle_connect_input_paste("http://localhost:11434/v1", &mut state));
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
    handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;

    let reg = mehh_coding_agent::models_config::ModelRegistry::load_with_path(&models_file).unwrap();
    assert_eq!(
        reg.provider_config("ollama")
            .and_then(|c| c.base_url.as_deref()),
        Some("http://localhost:11434/v1")
    );
}

#[tokio::test]
async fn test_model_switch_wires_thinking_and_persists_default_model() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _env_clear = ProviderEnvClearGuard::clear_all();
    let dir = crate::TempTestDir::new("tui_thinking_wire");
    let home = dir.path().join("home");
    let _home = crate::HomeGuard::enter(&home, &_env_lock);
    let auth_file = dir.path().join("auth.json");
    let models_file = dir.path().join("models.json");
    let disc_file = dir.path().join("discovered-models.json");
    let settings_file = dir.path().join("settings.json");

    mehh_coding_agent::auth::save_credential(
        "anthropic",
        &mehh_ai::StoredCredential::ApiKey {
            key: Some("sk-ant-test".to_string()),
            env: None,
        },
        Some(&auth_file),
    )
    .unwrap();
    mehh_coding_agent::auth::save_credential(
        "openai",
        &mehh_ai::StoredCredential::ApiKey {
            key: Some("sk-openai-test".to_string()),
            env: None,
        },
        Some(&auth_file),
    )
    .unwrap();

    let mut session = make_test_session_in(home.join("ws"));
    let mut state = InteractiveState::new(Vec::new(), &session.settings);
    state.auth_file = Some(auth_file);
    state.models_file = Some(models_file);
    state.discovered_models_file = Some(disc_file);
    state.settings_file = Some(settings_file.clone());

    assert_eq!(session.thinking_level(), None);

    apply_interactive_model_switch("anthropic/claude-sonnet-5-5", &mut session, &mut state).await;
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Medium));
    let saved = mehh_coding_agent::settings::SettingsManager::load_file(&settings_file).unwrap();
    assert_eq!(saved.default_provider.as_deref(), Some("anthropic"));
    assert_eq!(saved.default_model.as_deref(), Some("claude-sonnet-5-5"));

    apply_interactive_model_switch("openai/gpt-4.1", &mut session, &mut state).await;
    assert_eq!(session.thinking_level(), None);
    state.selector = None;
    handle_slash_command("/thinking", &mut session, &mut state, None).await;
    assert!(state.selector.is_none());
    assert!(state.items.iter().any(|it| {
        matches!(it, TranscriptItem::System(s) if s.contains("does not support extended thinking"))
    }));

    apply_interactive_model_switch("anthropic/claude-sonnet-5-5", &mut session, &mut state).await;
    assert_eq!(session.thinking_level(), Some(ThinkingLevel::Medium));
}

#[tokio::test]
async fn test_discovery_preserves_keyless_ollama_and_ignores_stale_batches() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _env_clear = ProviderEnvClearGuard::clear_all();

    let dir = crate::TempTestDir::new("tui_disc_ollama");
    let home = dir.path().join("home");
    let _home = crate::HomeGuard::enter(&home, &_env_lock);
    let auth_file = dir.path().join("auth.json");
    let models_file = dir.path().join("models.json");
    let disc_file = dir.path().join("discovered-models.json");
    let settings_file = dir.path().join("settings.json");

    mehh_coding_agent::models_config::upsert_custom_provider(
        "ollama",
        "http://127.0.0.1:11434/v1",
        None,
        Some(&models_file),
    )
    .unwrap();
    let ollama_model = mehh_ai::Model {
        id: "llama3".to_string(),
        name: "Llama 3".to_string(),
        api: "openai-completions".to_string(),
        provider: "ollama".to_string(),
        base_url: "http://127.0.0.1:11434/v1".to_string(),
        ..Default::default()
    };
    mehh_coding_agent::models_config::save_discovered_provider_models(
        "ollama",
        std::slice::from_ref(&ollama_model),
        Some(&disc_file),
    )
    .unwrap();

    let mut session = make_test_session_in(home.join("ws"));
    let prov = AgentSession::default_provider_for_model(&ollama_model);
    session.set_model(ollama_model, prov);
    assert!(session.api_key.is_none());

    let mut state = InteractiveState::new(Vec::new(), &session.settings);
    state.auth_file = Some(auth_file.clone());
    state.models_file = Some(models_file);
    state.discovered_models_file = Some(disc_file);
    state.settings_file = Some(settings_file);

    // Connect OpenAI as well; render idle discovery status and ensure stale batch_ids are dropped
    // and matching batch completion does NOT hijack active keyless Ollama.
    mehh_coding_agent::auth::save_credential(
        "openai",
        &mehh_ai::StoredCredential::ApiKey {
            key: Some("sk-openai-test".to_string()),
            env: None,
        },
        Some(&auth_file),
    )
    .unwrap();
    state.discovery_batch_id = 2;
    state.discovery_pending = 1;
    state.discovery_status = Some("Fetching models for openai...".to_string());
    assert!(!state.is_busy);
    assert!(state.status.is_none());

    let editor = Editor::new();
    let frame = render_interactive_frame(&state, &editor, &session, 100, 28);
    assert!(
        frame.iter().any(|l| l.contains("Fetching models for openai...")),
        "discovery banner must render while session is idle"
    );

    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let gpt4o = mehh_coding_agent::models_config::ModelRegistry::builtin_only()
        .resolve("openai", Some("gpt-4.1"))
        .unwrap();

    let items_before = state.items.len();
    let _ = handle_agent_signal_async(
        AgentSignal::ModelsDiscovered(Box::new(crate::events::ModelsDiscoveredPayload {
            batch_id: 1,
            provider: "openai".to_string(),
            result: Ok((vec![gpt4o.clone()], None)),
        })),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;
    assert_eq!(state.items.len(), items_before, "stale batch must be ignored");
    assert_eq!(state.discovery_pending, 1);

    let _ = handle_agent_signal_async(
        AgentSignal::ModelsDiscovered(Box::new(crate::events::ModelsDiscoveredPayload {
            batch_id: 2,
            provider: "openai".to_string(),
            result: Ok((vec![gpt4o], None)),
        })),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;

    assert_eq!(state.discovery_pending, 0);
    assert!(state.discovery_status.is_none());
    assert_eq!(
        session.model.provider, "ollama",
        "keyless active custom provider must not be overwritten when another provider discovers models"
    );
    assert_eq!(session.model.id, "llama3");
}

#[tokio::test]
async fn test_settings_thinking_cycle_reaches_all_levels_on_non_reasoning_and_always_on_models() {
    let dir = crate::TempTestDir::new("tui_settings_think_cycle");
    let settings_file = dir.path().join("settings.json");
    let reg = mehh_coding_agent::models_config::ModelRegistry::builtin_only();
    let gpt4o = reg.resolve("openai", Some("gpt-4.1")).unwrap();
    let mut gemini_pro = gpt4o.clone();
    gemini_pro.id = "o3".to_string();
    gemini_pro.reasoning = true;

    let mut session = make_test_session();
    let prov4o = AgentSession::default_provider_for_model(&gpt4o);
    session.set_model(gpt4o, prov4o);
    session.sync_thinking_for_model(true);

    let mut state = InteractiveState::new(Vec::new(), &session.settings);
    state.settings_file = Some(settings_file.clone());
    let kb = Keybindings::default_bindings();
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();

    handle_slash_command("/settings", &mut session, &mut state, None).await;
    let think_idx = state
        .selector
        .as_ref()
        .unwrap()
        .settings_list
        .as_ref()
        .unwrap()
        .items
        .iter()
        .position(|i| i.id == "default_thinking_level")
        .unwrap();
    state
        .selector
        .as_mut()
        .unwrap()
        .settings_list
        .as_mut()
        .unwrap()
        .selected = think_idx;

    let mut seen_4o = Vec::new();
    for _ in 0..7 {
        handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
        seen_4o.push(session.settings.default_thinking_level.unwrap());
    }
    assert_eq!(
        seen_4o,
        vec![
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::Xhigh,
            ThinkingLevel::Max,
            ThinkingLevel::Off,
        ],
        "non-reasoning model must still cycle all persisted default thinking levels"
    );

    // Switch to always-on reasoning model (gemini-2.5-pro): must cycle all 7 levels starting after current (Medium) -> High -> Xhigh -> Max -> Off -> Minimal -> Low -> Medium.
    state.selector = None;
    session.settings.default_thinking_level = None;
    let prov_gem = AgentSession::default_provider_for_model(&gemini_pro);
    session.set_model(gemini_pro, prov_gem);
    session.sync_thinking_for_model(true);

    handle_slash_command("/settings", &mut session, &mut state, None).await;
    state
        .selector
        .as_mut()
        .unwrap()
        .settings_list
        .as_mut()
        .unwrap()
        .selected = think_idx;

    let mut seen_gem = Vec::new();
    for _ in 0..7 {
        handle_non_approval_selector_key("enter", &kb, &mut session, &mut state, &agent_tx).await;
        seen_gem.push(session.settings.default_thinking_level.unwrap());
    }
    assert_eq!(
        seen_gem,
        vec![
            ThinkingLevel::High,
            ThinkingLevel::Xhigh,
            ThinkingLevel::Max,
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
        ],
        "always-on model must still reach every persisted default level"
    );
}

#[test]
fn scoped_panic_hook_skips_restore_when_panicking_and_restores_normally() {
    use std::sync::atomic::AtomicBool;

    let restored_normal = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&restored_normal);
        let _hook = crate::events::ScopedPanicHook::with_restore(move || {
            flag.store(true, Ordering::SeqCst);
        });
    }
    assert!(
        restored_normal.load(Ordering::SeqCst),
        "normal drop must invoke restore closure"
    );

    let restored_unwind = Arc::new(AtomicBool::new(false));
    let flag_unwind = Arc::clone(&restored_unwind);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _hook = crate::events::ScopedPanicHook::with_restore(move || {
            flag_unwind.store(true, Ordering::SeqCst);
        });
        panic!("simulated panic during unwind");
    }));
    assert!(res.is_err());
    assert!(
        !restored_unwind.load(Ordering::SeqCst),
        "drop while unwinding must skip restore closure to avoid double-panic abort"
    );
}

#[tokio::test]
async fn idle_case_insensitive_login_and_nested_follow_up_login_are_handled_and_scrubbed() {
    let dir = crate::TempTestDir::new("idle_login_case");
    let auth_file = dir.path().join("auth.json");
    let mut session = make_test_session();
    session.model.provider = "openai".to_string();
    let mut state = make_test_state();
    state.auth_file = Some(auth_file.clone());

    assert_eq!(
        handle_slash_command(
            "/LOGIN openai sk-secret-123",
            &mut session,
            &mut state,
            None)
        .await,
        SlashCommandOutcome::Handled
    );
    let entries = mehh_coding_agent::auth::load_auth_entries(Some(&auth_file)).unwrap();
    assert!(entries.contains_key("openai"));
    assert_eq!(session.api_key.as_deref(), Some("sk-secret-123"));
    for item in &state.items {
        let TranscriptItem::System(msg) = item else {
            continue;
        };
        assert!(!msg.contains("sk-secret-123"), "secret leaked: {msg}");
    }

    for nested in [
        "/follow-up /login openai sk-secret-456",
        "/FOLLOW-UP /follow-up /LOGIN openai sk-secret-789",
    ] {
        assert_eq!(
            handle_slash_command(nested, &mut session, &mut state, None).await,
            SlashCommandOutcome::Handled
        );
        assert!(
            session.follow_up_queue.lock().unwrap().is_empty(),
            "nested /login must not be queued as follow-up: {nested}"
        );
        let Some(TranscriptItem::System(last)) = state.items.last() else {
            panic!("expected system notice");
        };
        assert_eq!(
            last,
            "Cannot queue /login as a follow-up; run /login directly."
        );
        assert!(!last.contains("sk-secret"), "secret leaked: {last}");
    }

    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();
    editor.set_text("normal prompt");
    let _ = editor.handle_editor_key("enter", &kb);
    crate::events::scrub_sensitive_submission(&mut editor);

    editor.set_text("/FOLLOW-UP /follow-up /LOGIN openai sk-secret-789");
    let _ = editor.handle_editor_key("enter", &kb);
    crate::events::scrub_sensitive_submission(&mut editor);
    assert_eq!(editor.history, vec!["normal prompt".to_string()]);
}

#[tokio::test]
async fn c11_overflow_after_drained_steering_uses_case_b_and_does_not_retry_from_scratch() {
    let dir = temp_dir("mehh_c11_steering_overflow");
    let session_mgr = SessionManager::in_memory(&dir);
    let faux = mehh_ai::FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("summary of prefix"),
        mehh_ai::faux_assistant_message("continued after compaction"),
    ]);
    let mut session = AgentSession::new(
        dir.clone(),
        mehh_ai::faux_model(),
        Arc::new(faux),
        session_mgr,
        Settings::default(),
    );
    // Seed existing history so prepare_overflow_compaction has entries to compact.
    for i in 0..10 {
        session
            .session_mut()
            .append_message(Message::User(mehh_ai::UserMessage {
                content: UserContent::Text(format!("prior prompt {i} {}", "x".repeat(200))),
                timestamp: mehh_ai::now_ms(),
            }))
            .unwrap();
        session
            .session_mut()
            .append_message(Message::Assistant(mehh_ai::faux_assistant_message(format!(
                "prior answer {i} {}",
                "y".repeat(200)
            ))))
            .unwrap();
    }
    session.model.context_window = 200;

    let mut state = make_test_state();
    state.last_prompt_text = Some("initial".to_string());
    state.last_prompt_content = Some((Arc::from("initial"), Arc::from([])));

    // Overflow after a drained steering UserMessage (no ToolResult in turn messages!)
    let mut overflow_ast = mehh_ai::faux_assistant_message("");
    overflow_ast.stop_reason = StopReason::Error;
    overflow_ast.error_message = Some("prompt is too long: context_length_exceeded".to_string());
    let messages = vec![
        Message::User(mehh_ai::UserMessage {
            content: UserContent::Text("initial".to_string()),
            timestamp: mehh_ai::now_ms(),
        }),
        Message::Assistant(mehh_ai::faux_assistant_message("first step")),
        Message::User(mehh_ai::UserMessage {
            content: UserContent::Text("steering message".to_string()),
            timestamp: mehh_ai::now_ms(),
        }),
        Message::Assistant(overflow_ast),
    ];

    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let outcome = handle_agent_signal_async(
        AgentSignal::Finished(Default::default(), messages),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;
    assert_eq!(outcome, SignalOutcome::RetryStarted);

    // The completed prefix (3 messages before trailing overflow) must have been persisted.
    let ctx = session.session().build_context_messages();
    assert!(
        ctx.iter()
            .any(|m| matches!(m, Message::User(u) if u.content.text() == "steering message")),
        "Case B must persist completed prefix before compaction"
    );

    let sig = agent_rx.recv().await.expect("OverflowCompacted signal");
    match sig {
        AgentSignal::OverflowCompacted(payload) => {
            let crate::events::OverflowCompactedPayload {
                prefix_persisted, ..
            } = *payload;
            assert!(
                prefix_persisted,
                "C11: non-turn-0 overflow without ToolResult must use Case B (prefix_persisted = true)"
            );
        }
        other => panic!("unexpected signal: {:?}", std::mem::discriminant(&other)),
    }

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn c12_at_file_autocomplete_closes_on_exact_match_and_quotes_spaces() {
    let dir = temp_dir("mehh_c12_at_spaces");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src").join("alpha.rs"), "fn a() {}").unwrap();
    std::fs::write(dir.join("notes with spaces.txt"), "hello").unwrap();

    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();

    // 1. Selecting a file with spaces produces @"..." value
    editor.set_text("check @notes");
    let t1 = editor.text();
    update_autocomplete_with_cwd(&mut editor, &t1, &dir);
    let ac = editor.autocomplete.as_ref().expect("popup for @notes");
    let space_item = ac
        .items
        .iter()
        .find(|i| i.label == "notes with spaces.txt")
        .expect("space file candidate");
    assert_eq!(space_item.id, "@\"notes with spaces.txt\"");

    // 2. Accepting @src/alpha.rs and re-running autocomplete must NOT re-open popup
    editor.set_text("check @src/alpha.rs");
    let t2 = editor.text();
    update_autocomplete_with_cwd(&mut editor, &t2, &dir);
    assert!(
        editor.autocomplete.is_none(),
        "C12: exact @file match must keep autocomplete closed"
    );

    // 3. Quoted exact match with backslashes also stays closed
    editor.set_text("check @\"src\\alpha.rs\"");
    let t3 = editor.text();
    update_autocomplete_with_cwd(&mut editor, &t3, &dir);
    assert!(
        editor.autocomplete.is_none(),
        "C12: quoted/backslash exact @file match must stay closed"
    );
    let _ = kb;
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn c13_expand_prompt_with_files_preserves_quotes_contractions_indentation_and_emails() {
    let dir = temp_dir("mehh_c13_expand");
    std::fs::write(dir.join("notes.txt"), "file body").unwrap();
    std::fs::write(dir.join("my doc.txt"), "spaced body").unwrap();

    // Prompt with no @file tokens at boundary preserves everything verbatim
    let raw_no_file = "I don't know what's \"wrong\" with {\"a\": 1}\n  indented line\nemail user@example.com";
    let (out_no_file, blocks_no_file) = expand_prompt_with_files(&dir, raw_no_file).unwrap();
    assert_eq!(out_no_file, raw_no_file);
    assert!(blocks_no_file.is_empty());

    // Prompt mixing contractions, quotes, indentation, email, and real @file tokens
    let mixed = "don't touch \"it's\" or user@example.com:\n  @notes.txt\nand @\"my doc.txt\"";
    let (out_mixed, blocks_mixed) = expand_prompt_with_files(&dir, mixed).unwrap();
    assert!(out_mixed.starts_with("don't touch \"it's\" or user@example.com:\n  <file name=\"notes.txt\">"));
    assert!(out_mixed.contains("file body"));
    assert!(out_mixed.contains("\nand <file name=\"my doc.txt\">"));
    assert!(out_mixed.contains("spaced body"));
    assert!(blocks_mixed
        .iter()
        .any(|b| matches!(b, UserContentBlock::Text(t) if t.text == out_mixed)));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn i26_new_resume_import_tree_clear_todo_and_sync_usage() {
    let dir = temp_dir("mehh_i26_sync");
    let file_a = dir.join("sess_a.jsonl");
    let mut sm_a = SessionManager::create_file_with_id(&file_a, &dir, "sess-a").unwrap();
    sm_a.append_message(Message::User(mehh_ai::UserMessage {
        content: UserContent::Text("hello a".to_string()),
        timestamp: mehh_ai::now_ms(),
    }))
    .unwrap();
    let mut ast_a = mehh_ai::faux_assistant_message("reply a");
    ast_a.usage = Usage {
        input: 150,
        output: 40,
        total_tokens: 190,
        cost: UsageCost {
            total: 0.0125,
            ..UsageCost::default()
        },
        ..Usage::default()
    };
    sm_a.append_message(Message::Assistant(ast_a)).unwrap();

    let mut session = AgentSession::new(
        dir.clone(),
        mehh_ai::faux_model(),
        Arc::new(mehh_ai::FauxProvider::new()),
        SessionManager::in_memory(&dir),
        Settings::default(),
    );
    let mut state = make_test_state();
    state.total_input_tokens = 999;
    state.total_output_tokens = 888;
    state.total_cost = 9.99;
    session.todo_state.write().await.add("stale todo".into());

    // /import must clear todo_state and recompute transcript + usage from imported session
    handle_slash_command(
        &format!("/import {}", file_a.display()),
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert!(session.todo_state.read().await.items.is_empty());
    assert_eq!(state.total_input_tokens, 150);
    assert_eq!(state.total_output_tokens, 40);
    assert!((state.total_cost - 0.0125).abs() < 1e-9);
    assert!(state
        .items
        .iter()
        .any(|it| matches!(it, TranscriptItem::User(s) if s == "hello a")));

    // /new must clear todo_state and reset usage totals
    session.todo_state.write().await.add("todo before new".into());
    handle_slash_command("/new", &mut session, &mut state, None).await;
    assert!(session.todo_state.read().await.items.is_empty());
    assert_eq!(state.total_input_tokens, 0);
    assert_eq!(state.total_output_tokens, 0);
    assert_eq!(state.total_cost, 0.0);

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn i27_ready_for_turn_ignores_stale_provider_api_key() {
    let mut session = make_test_session();
    session.model.provider = "anthropic".to_string();
    session.set_api_key(Some("anthropic-key".to_string()));
    let mut state = make_test_state();
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let cancel = CancellationToken::new();

    // Cancelled signal does not even run; here we test mismatched provider_name ("openai")
    let outcome = handle_agent_signal_async(
        AgentSignal::ReadyForTurn(Box::new(crate::events::ReadyForTurnPayload {
            op_generation: state.active_fg_op_gen,
            prompt_text: "hello".to_string(),
            blocks: Vec::new(),
            provider_name: "openai".to_string(),
            new_api_key: mehh_coding_agent::agent_session::ApiKeyRefreshOutcome::Resolved(Some(
                "stale-openai-key".to_string(),
            )),
            new_worker_api_key: None,
            new_auxiliary_api_key: None,
            compaction: None,
            worker_warning: None,
            warning: None,
            mcp_refresh_results: None,
            cancel,
        })),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;
    assert_eq!(outcome, SignalOutcome::RetryStarted);
    assert_eq!(
        session.api_key.as_deref(),
        Some("anthropic-key"),
        "I27: stale ReadyForTurn for another provider must not overwrite current provider api_key"
    );
}

#[tokio::test]
async fn i29_drain_agent_signals_async_updates_turn_timestamps_and_thinking_elapsed() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let started = std::time::Instant::now() - Duration::from_millis(500);
    *state.turn_started_at.lock().unwrap() = Some(started);
    state.push_item(TranscriptItem::Assistant {
        thinking: "thought".to_string(),
        text: "answer".to_string(),
    });
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    agent_tx
        .send(AgentSignal::Finished(Default::default(), vec![Message::Assistant(
            mehh_ai::faux_assistant_message("answer"),
        )]))
        .unwrap();

    let mut turn_running = true;
    let mut background_busy = false;
    let drained = crate::events::drain_agent_signals_async(
        &mut agent_rx,
        &mut session,
        &mut state,
        &agent_tx,
        None,
        &mut turn_running,
        &mut background_busy,
    )
    .await;
    assert!(drained);
    assert!(!turn_running);
    assert!(state.turn_completed_at.lock().unwrap().is_some());
    assert!(
        state.thinking_elapsed.lock().unwrap().contains_key(&0),
        "I29: drain_agent_signals_async must record thinking_elapsed on TurnEnded"
    );
}

#[test]
fn i30_and_minor_autocomplete_cursor_sync_and_pageup_scroll_guard() {
    let dir = temp_dir("mehh_i30_ac_sync");
    std::fs::write(dir.join("alpha.txt"), "a").unwrap();
    let mut session = make_test_session();
    session.cwd = dir.clone();
    let state = make_test_state();
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();

    editor.set_text("open @al");
    let t = editor.text();
    update_autocomplete_with_cwd(&mut editor, &t, &dir);
    assert!(editor.autocomplete.is_some());

    // PageUp/PageDown must NOT be hijacked for transcript scrolling while autocomplete is open
    assert!(!crate::events::should_handle_transcript_scroll(&editor, "pageup"));
    assert!(!crate::events::should_handle_transcript_scroll(&editor, "pagedown"));

    // Arrow keys stay in popup; cursor movement ("home") returning EditorOutput::None syncs/closes popup
    assert_eq!(editor.handle_editor_key("home", &kb), EditorOutput::None);
    crate::events::sync_autocomplete_on_editor_none(&mut editor, "home", &session, &state);
    assert!(
        editor.autocomplete.is_none(),
        "I30: moving cursor away from @token must close stale autocomplete popup"
    );
    assert!(crate::events::should_handle_transcript_scroll(&editor, "pageup"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn agent_signal_enum_size_is_bounded() {
    assert!(
        std::mem::size_of::<AgentSignal>() <= 64,
        "AgentSignal size grew to {} bytes",
        std::mem::size_of::<AgentSignal>()
    );
}

#[test]
fn completed_transcript_items_reuse_arc_lines_across_busy_ticks() {
    let session = make_test_session();
    let mut state = make_test_state();
    let editor = Editor::new();

    state.push_item(TranscriptItem::Assistant {
        thinking: "prior thinking".to_string(),
        text: "prior answer".to_string(),
    });
    state.thinking_elapsed.lock().unwrap().insert(0, 1200);
    state.push_item(TranscriptItem::User("next".to_string()));
    state.push_item(TranscriptItem::Assistant {
        thinking: "active thinking".to_string(),
        text: String::new(),
    });
    state.is_busy = true;
    *state.turn_started_at.lock().unwrap() = Some(std::time::Instant::now());

    let _ = render_interactive_frame(&state, &editor, &session, 80, 24);
    let ptr_first = {
        let cache = state.transcript_cache.lock().unwrap();
        Arc::as_ptr(&cache[0].as_ref().unwrap().lines)
    };

    std::thread::sleep(Duration::from_millis(85));
    state.loader.tick();
    let _ = render_interactive_frame(&state, &editor, &session, 80, 24);
    let ptr_second = {
        let cache = state.transcript_cache.lock().unwrap();
        Arc::as_ptr(&cache[0].as_ref().unwrap().lines)
    };

    assert_eq!(
        ptr_first, ptr_second,
        "completed Assistant transcript entry must reuse Arc<[String]> across 80ms busy ticks"
    );
}

#[test]
fn incremental_streaming_markdown_matches_full_document_render() {
    let dark = Theme::load(Some("dark"));
    let light = Theme::load(Some("light"));
    let doc = concat!(
        "# Title Heading\n\n",
        "First paragraph with **bold**, *italic*, and `inline_code` that spans multiple words across the terminal width.\n\n",
        "```rust\n",
        "fn alpha() {\n\n",
        "    println!(\"inside code fence with blank line\");\n",
        "}\n",
        "```\n\n",
        "## Section Two\n\n",
        "Paragraph before a list and table section with enough text to cross the split threshold cleanly.\n\n",
        "### Details Table\n\n",
        "| Col A | Col B |\n",
        "| ----- | ----- |\n",
        "| one   | two   |\n\n",
        "- item one\n",
        "- item two\n\n",
        "> Quoted remark after list.\n\n",
        "Final concluding paragraph with plenty of characters to verify incremental tail appending.\n"
    );

    let mut cache: Option<crate::state::StreamingMarkdownPrefix> = None;
    let mut step = 12usize;
    while step <= doc.len() {
        while step < doc.len() && !doc.is_char_boundary(step) {
            step += 1;
        }
        let prefix = &doc[..step];
        let (inc_lines, next_cache) =
            crate::render::render_markdown_incremental(prefix, &dark, 72, cache.as_ref(), 1);
        let full_lines = mehh_tui::render_markdown(prefix, &dark, 72);
        assert_eq!(
            inc_lines, full_lines,
            "mismatch at streaming prefix byte {step}"
        );
        cache = next_cache;
        if step == doc.len() {
            break;
        }
        step = (step + 37).min(doc.len());
    }
    assert!(
        cache.is_some(),
        "multi-block document above threshold should populate incremental prefix cache"
    );

    // Width change, theme generation change, and text shrink must match full render.
    let (narrow_lines, _) =
        crate::render::render_markdown_incremental(doc, &dark, 40, cache.as_ref(), 1);
    assert_eq!(narrow_lines, mehh_tui::render_markdown(doc, &dark, 40));

    let (light_lines, _) =
        crate::render::render_markdown_incremental(doc, &light, 72, cache.as_ref(), 2);
    assert_eq!(light_lines, mehh_tui::render_markdown(doc, &light, 72));

    let shrunk = &doc[..300];
    let (shrunk_lines, _) =
        crate::render::render_markdown_incremental(shrunk, &dark, 72, cache.as_ref(), 1);
    assert_eq!(shrunk_lines, mehh_tui::render_markdown(shrunk, &dark, 72));

    // Reference link definitions must fall back safely and remain identical to full render.
    let with_ref = format!("{doc}\nSee [ref][k] here.\n\n[k]: https://example.com\n");
    let (ref_lines, ref_cache) =
        crate::render::render_markdown_incremental(&with_ref, &dark, 72, cache.as_ref(), 1);
    assert!(ref_cache.is_none(), "reference-link document must bypass split cache");
    assert_eq!(ref_lines, mehh_tui::render_markdown(&with_ref, &dark, 72));
}

#[tokio::test]
async fn step4_signals_busy_guards_and_error_preview_cap() {
    let dir = crate::TempTestDir::new("step4_signals");
    let mut session = make_test_session();
    session.cwd = dir.path().to_path_buf();
    let mut state = make_test_state();

    // [I8.7] Mid-stream TranscriptItem::System must not split active Assistant bubble,
    // while ToolCall + System still starts a fresh Assistant turn after the tool.
    let dummy_ast = mehh_ai::faux_assistant_message("");
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageStart {
            message: Message::Assistant(dummy_ast.clone()),
        },
    );
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageUpdate {
            message: dummy_ast.clone(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "part1 ".to_string(),
                partial: dummy_ast.clone(),
            },
        },
    );
    state.push_item(TranscriptItem::System("Queued follow-up".to_string()));
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageUpdate {
            message: dummy_ast.clone(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "part2".to_string(),
                partial: dummy_ast,
            },
        },
    );
    let assistant_count = state
        .items
        .iter()
        .filter(|it| matches!(it, TranscriptItem::Assistant { .. }))
        .count();
    assert_eq!(
        assistant_count, 1,
        "I8.7: mid-stream System notice must not split one Assistant response into multiple items: {:?}",
        state.items
    );

    // [M8.8] Multi-block ToolExecutionEnd error output_preview must be capped at 8 total lines
    let mut tool_args = serde_json::Map::new();
    tool_args.insert("command".to_string(), serde_json::json!("fail"));
    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionStart {
            tool_call_id: "tc_multi".to_string(),
            tool_name: "bash".to_string(),
            args: tool_args,
        },
    );
    let mut err_blocks = Vec::new();
    for b in 0..3 {
        let mut chunk = String::new();
        for l in 0..6 {
            chunk.push_str(&format!("b{b}_line{l}\n"));
        }
        err_blocks.push(mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: chunk,
            text_signature: None,
        }));
    }
    let mut err_res = mehh_agent::AgentToolResult::text("");
    err_res.content = err_blocks;
    err_res.is_error = Some(true);
    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionEnd {
            tool_call_id: "tc_multi".to_string(),
            tool_name: "bash".to_string(),
            result: err_res,
            is_error: true,
            duration_ms: None,
        },
    );
    let preview_len = state
        .items
        .iter()
        .rev()
        .find_map(|it| match it {
            TranscriptItem::ToolCall { output_preview, .. } => Some(output_preview.len()),
            _ => None,
        })
        .unwrap();
    assert!(
        preview_len <= 8,
        "M8.8: multi-block ToolExecutionEnd error preview exceeded 8 lines: {preview_len}"
    );

    // [M8.2] An aborted/failed empty Turn 2 must NOT overwrite Turn 1's thinking_elapsed
    let mut m82_state = make_test_state();
    m82_state.push_item(TranscriptItem::User("turn 1".to_string()));
    m82_state.push_item(TranscriptItem::Assistant {
        thinking: "t1".to_string(),
        text: "a1".to_string(),
    });
    m82_state.thinking_elapsed.lock().unwrap().insert(1, 1234);
    m82_state.push_item(TranscriptItem::User("turn 2".to_string()));
    m82_state.turn_start_idx = Some(2);
    *m82_state.turn_started_at.lock().unwrap() =
        Some(std::time::Instant::now() - Duration::from_millis(50));
    crate::events::apply_signal_outcome(SignalOutcome::TurnEnded, &mut m82_state, &mut true);
    assert_eq!(
        m82_state.thinking_elapsed.lock().unwrap().get(&1).copied(),
        Some(1234),
        "M8.2: failed Turn 2 without Assistant item must not overwrite Turn 1's thinking_elapsed"
    );

    // [I8.5] While busy: ClickAction::OpenConnectProvider, SelectorKind::Model, and ModelsDiscovered must NOT switch model or open modal
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut busy_state = make_test_state();
    busy_state.is_busy = true;
    let orig_model_id = session.model.id.clone();

    busy_state.click_regions.lock().unwrap().push(
        crate::ClickRegion {
            row: 0,
            col_start: 0,
            col_end: 5,
            action: ClickAction::OpenConnectProvider,
        },
    );
    let click_evt = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 1,
        row: 0,
        modifiers: crossterm::event::KeyModifiers::NONE,
    };
    let _ = crate::events::handle_mouse_event_inner(
        click_evt,
        &mut session,
        &mut busy_state,
        &mut Editor::new(),
        &mut WheelScrollAccelerator::default(),
        &Keybindings::default_bindings(),
        &agent_tx,
    )
    .await;
    assert!(
        busy_state.selector.is_none(),
        "I8.5: ClickAction::OpenConnectProvider must not open modal while turn is busy"
    );

    busy_state.discovery_batch_id = 7;
    busy_state.discovery_pending = 1;
    busy_state.discovery_open_picker = true;
    session.model.provider = "anthropic".to_string();
    session.set_api_key(None);
    handle_agent_signal_async(
        AgentSignal::ModelsDiscovered(Box::new(crate::events::ModelsDiscoveredPayload {
            batch_id: 7,
            provider: "anthropic".to_string(),
            result: Ok((vec![mehh_ai::faux_model()], None)),
        })),
        &mut session,
        &mut busy_state,
        &agent_tx,
    )
    .await;
    assert!(
        busy_state.selector.is_none(),
        "I8.5: ModelsDiscovered must not open model picker while turn is busy"
    );
    assert_eq!(
        session.model.id, orig_model_id,
        "I8.5: ModelsDiscovered must not auto-switch active model mid-turn"
    );

    // [I8.5] SelectorKind::Model also rejects Enter while busy
    busy_state.selector = Some(Selector {
        kind: SelectorKind::Model,
        list: SelectList::new(
            vec![SelectItem::new("openai/gpt-4o", "gpt-4o")],
            4,
        ),
        settings_list: None,
    });
    let _ = handle_non_approval_selector_key(
        "enter",
        &Keybindings::default_bindings(),
        &mut session,
        &mut busy_state,
        &agent_tx,
    )
    .await;
    assert_eq!(
        session.model.id, orig_model_id,
        "I8.5: SelectorKind::Model must not switch active model mid-turn"
    );

    // [C8.3] drain_agent_signals_report_async reports drained_any=true even for idle SystemMessage
    let (sig_tx, mut sig_rx) = tokio::sync::mpsc::unbounded_channel();
    sig_tx
        .send(AgentSignal::SystemMessage("idle notice".to_string()))
        .unwrap();
    let mut turn_running = false;
    let mut background_busy = false;
    let drained_any = crate::events::drain_agent_signals_report_async(
        &mut sig_rx,
        &mut session,
        &mut busy_state,
        &sig_tx,
        None,
        &mut turn_running,
        &mut background_busy,
    )
    .await;
    assert!(!turn_running);
    assert!(
        drained_any,
        "C8.3: drain_agent_signals_report_async must flag drained_any=true for idle signals"
    );

    // [M8.7] start_turn tracks AbortHandle in state.turn_handles and aborts cleanly
    let mut t_state = make_test_state();
    let mut t_session = make_test_session();
    t_session.cwd = dir.path().to_path_buf();
    start_turn(&t_session, &mut t_state, "hello", Vec::new(), &sig_tx);
    assert_eq!(
        t_state.turn_handles.len(),
        1,
        "M8.7: start_turn must register AbortHandle in state.turn_handles"
    );
    t_state.abort_turn_tasks();
    assert!(t_state.turn_handles.is_empty());
}

#[tokio::test]
async fn wave4b_1_panic_hook_busy_submit_and_scroll_reset() {
    assert!(!crate::events::should_restore_terminal_on_panic_active());
    let restore_across_thread = std::thread::spawn(|| {
        let _hook = crate::events::ScopedPanicHook::with_restore(|| {});
        // Installed via atomic terminal counter check in production:
        !crate::events::should_restore_terminal_on_panic_active()
    })
    .join()
    .unwrap();
    assert!(restore_across_thread);

    let mut state = make_test_state();
    let session = make_test_session();
    state.scroll_offset = 12;
    state.scroll_anchor.store(12, Ordering::Relaxed);
    crate::events::reset_scroll_to_bottom(&mut state);
    assert_eq!(state.scroll_offset, 0);
    assert_eq!(state.scroll_anchor.load(Ordering::Relaxed), 0);

    // While background_busy=true and turn_running=false, submit must NOT queue steer/follow-up.
    let outcome = crate::events::handle_busy_submit_or_notice(
        "do not steer background compact",
        false,
        false,
        true,
        &session,
        &mut state,
    )
    .await;
    assert_eq!(outcome, crate::events::BusySubmitOutcome::Rejected);
    assert_eq!(session.pending_steering_count(), 0);
    assert_eq!(session.pending_follow_up_count(), 0);
    assert!(state.items.iter().any(|i| matches!(
        i,
        TranscriptItem::System(s) if s.contains("background operation")
    )));
}

#[tokio::test]
async fn wave4b_2_async_signals_and_key_clearing() {
    use mehh_coding_agent::agent_session::ApiKeyRefreshOutcome;

    let _env_guard = crate::ENV_MUTEX.lock().await;
    let _env_clear = ProviderEnvClearGuard::clear_all();
    let dir = temp_dir("wave4b_2_signals");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let _home = crate::HomeGuard::enter(&dir, &_env_guard);
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel();

    // 1. ReadyForTurn Resolved(None) clears stale session key and worker key
    let mut session = make_test_session();
    session.model.provider = "openai".to_string();
    session.set_api_key(Some("stale-lead".to_string()));
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(Model {
            id: "claude-haiku".to_string(),
            name: "Claude Haiku".to_string(),
            api: "anthropic-messages".to_string(),
            provider: "anthropic".to_string(),
            ..Default::default()
        });
        lw.set_worker_api_key(Some("stale-worker".to_string()));
    }
    let mut state = make_test_state();
    state.auth_file = Some(dir.join("auth.json"));
    state.models_file = Some(dir.join("models.json"));
    state.discovered_models_file = Some(dir.join("discovered-models.json"));

    let _ = handle_agent_signal_async(
        AgentSignal::ReadyForTurn(Box::new(crate::events::ReadyForTurnPayload {
            op_generation: state.active_fg_op_gen,
            prompt_text: "hi".to_string(),
            blocks: Vec::new(),
            provider_name: "openai".to_string(),
            new_api_key: ApiKeyRefreshOutcome::Resolved(None),
            new_worker_api_key: Some(("anthropic".to_string(), None)),
            new_auxiliary_api_key: None,
            compaction: None,
            worker_warning: None,
            warning: None,
            mcp_refresh_results: None,
            cancel: CancellationToken::new(),
        })),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;
    assert_eq!(session.api_key, None);
    assert_eq!(
        mehh_ai::lock_recover(&session.lead_worker).worker_api_key,
        None
    );

    // 2. MessageEnd backfills thinking when text is already present, and vice versa
    state.push_item(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "existing text".to_string(),
    });
    let mut msg = mehh_ai::faux_assistant_message("ignored");
    msg.content = vec![
        AssistantContentBlock::Thinking(mehh_ai::ThinkingContent {
            thinking: "backfilled thought".to_string(),
            thinking_signature: None,
            redacted: None,
        }),
        AssistantContentBlock::Text(mehh_ai::TextContent {
            text: "replacement text".to_string(),
            text_signature: None,
        }),
    ];
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageEnd {
            message: Message::Assistant(msg),
        },
    );
    match state.items.last() {
        Some(TranscriptItem::Assistant { thinking, text }) => {
            assert_eq!(thinking, "backfilled thought");
            assert_eq!(text, "existing text");
        }
        other => panic!("expected Assistant item, got {other:?}"),
    }

    // 3. ModelsDiscovered auto-switches using in-memory `first` model even if cache is empty/unwritten
    let mut sw_session = make_test_session();
    sw_session.model.provider = "anthropic".to_string();
    sw_session.set_api_key(None);
    let mut sw_state = make_test_state();
    sw_state.auth_file = Some(dir.join("auth2.json"));
    sw_state.models_file = Some(dir.join("models2.json"));
    sw_state.discovered_models_file = Some(dir.join("nonexistent-dir").join("disc.json"));
    std::fs::write(
        sw_state.auth_file.as_ref().unwrap(),
        r#"{"openrouter":{"type":"api_key","key":"sk-or-test"}}"#,
    )
    .unwrap();
    sw_state.discovery_batch_id = 7;
    sw_state.discovery_pending = 1;
    let first_model = mehh_ai::enrich_discovered_model(
        "openrouter",
        Model {
            id: "unwritten-inmem-model".to_string(),
            name: "InMem Model".to_string(),
            api: "openai-completions".to_string(),
            provider: "openrouter".to_string(),
            base_url: "https://openrouter.ai/api/v1".to_string(),
            reasoning: false,
            input: vec!["text".to_string()],
            context_window: 128000,
            max_tokens: 4096,
            ..Default::default()
        },
        &[],
    );
    let _ = handle_agent_signal_async(
        AgentSignal::ModelsDiscovered(Box::new(crate::events::ModelsDiscoveredPayload {
            batch_id: 7,
            provider: "openrouter".to_string(),
            result: Ok((vec![first_model], Some("cache write failed".to_string()))),
        })),
        &mut sw_session,
        &mut sw_state,
        &agent_tx,
    )
    .await;
    assert_eq!(sw_session.model.id, "unwritten-inmem-model");
    assert_eq!(sw_session.model.provider, "openrouter");

    // 4. finish_mcp_reconnect_signal counts only error-free servers
    let mut mcp_configs = std::collections::HashMap::new();
    mcp_configs.insert(
        "ok_srv".to_string(),
        mehh_mcp::McpServerConfig {
            enabled: Some(false),
            command: Some("echo".to_string()),
            ..Default::default()
        },
    );
    mcp_configs.insert(
        "bad_srv".to_string(),
        mehh_mcp::McpServerConfig {
            enabled: Some(false),
            command: Some("echo".to_string()),
            ..Default::default()
        },
    );
    let mut mcp_mgr = McpManager::connect_with_configs(&dir, mcp_configs).await;
    let outcomes = vec![
        (
            "ok_srv".to_string(),
            mehh_coding_agent::mcp_manager::McpReconnectTargetResult::Disabled,
        ),
        (
            "bad_srv".to_string(),
            mehh_coding_agent::mcp_manager::McpReconnectTargetResult::Failed("connect refused".to_string()),
        ),
    ];
    crate::events::finish_mcp_reconnect_signal(
        state.mcp_reconnect_generation,
        outcomes,
        Some(&mut mcp_mgr),
        &mut session,
        &mut state,
    )
    .await;
    assert!(matches!(
        state.items.last(),
        Some(TranscriptItem::System(s)) if s.starts_with("Reconnected 0 MCP server(s) — errors:")
    ));

    // 5. trigger_providers_model_refresh_with_registry opens picker when open_picker=true & launched==0
    let mut p_state = make_test_state();
    p_state.models_file = Some(dir.join("models3.json"));
    p_state.auth_file = Some(dir.join("auth3.json"));
    std::fs::write(
        p_state.auth_file.as_ref().unwrap(),
        r#"{"openrouter":{"type":"api_key","key":"sk-or-test"}}"#,
    )
    .unwrap();
    let empty_reg = mehh_coding_agent::models_config::ModelRegistry::builtin_only();
    crate::events::trigger_providers_model_refresh_with_registry(
        vec!["unknown-provider-no-url".to_string()],
        &empty_reg,
        &session,
        &mut p_state,
        true,
        &agent_tx,
    );
    assert_eq!(
        p_state.selector.as_ref().map(|s| s.kind),
        Some(SelectorKind::Model),
        "open_picker=true with launched==0 must still open model selector"
    );

    // 6. drain_agent_signals_report_async sets state.file_completion_warmed = true
    state.file_completion_warmed = false;
    agent_tx.send(AgentSignal::FileCompletionWarmed).unwrap();
    let _ = crate::events::drain_agent_signals_report_async(
        &mut agent_rx,
        &mut session,
        &mut state,
        &agent_tx,
        None,
        &mut false,
        &mut false,
    )
    .await;
    assert!(state.file_completion_warmed);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wave4b_2_overflow_truncates_kept_tool_result() {
    let _env_guard = crate::ENV_MUTEX.lock().await;
    let dir = temp_dir("wave4b_2_overflow");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let _home = crate::HomeGuard::enter(&dir, &_env_guard);

    let mut session = make_test_session();
    session.cwd = dir.clone();
    let mut state = make_test_state();
    state.last_prompt_text = Some("keep going".to_string());
    state.last_prompt_content = Some((Arc::from("keep going"), Arc::from([])));
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();

    // Seed an oversized kept tool call + result as the only session entries so prepare_overflow_compaction returns None.
    let ast_call = Message::Assistant(mehh_ai::AssistantMessage {
        content: vec![AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
            id: "tc-big".to_string(),
            name: "read".to_string(),
            arguments: serde_json::Map::new(),
            arguments_error: None,
            thought_signature: None,
        })],
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "test-model".to_string(),
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
        error_message: None,
        timestamp: 1,
    });
    session.session_mut().append_message(ast_call).unwrap();
    let tr = mehh_ai::ToolResultMessage {
        tool_call_id: "tc-big".to_string(),
        tool_name: "read".to_string(),
        content: vec![mehh_ai::ToolResultContentBlock::Text(
            mehh_ai::TextContent {
                text: "x".repeat(400_000),
                text_signature: None,
            },
        )],
        details: None,
        is_error: false,
        timestamp: 2,
        duration_ms: None,
        usage: None,
    };
    session
        .session_mut()
        .append_message(Message::ToolResult(tr))
        .unwrap();

    let turn_user = Message::User(mehh_ai::UserMessage {
        content: UserContent::Text("keep going".to_string()),
        timestamp: 2,
    });
    let overflow_err = Message::Assistant(mehh_ai::AssistantMessage {
        content: Vec::new(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "test-model".to_string(),
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Error,
        error_message: Some("prompt is too long: exceeded context length".to_string()),
        timestamp: 3,
    });
    let outcome = handle_agent_signal_async(
        AgentSignal::Finished(Default::default(), vec![turn_user, overflow_err]),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;
    assert_eq!(outcome, SignalOutcome::RetryStarted);
    let truncated_edit = session.session().entries().iter().find_map(|e| match &e.kind {
        mehh_coding_agent::session::SessionEntryKind::ContextEdit {
            replacement: Some(rep),
            ..
        } => {
            let blocks = rep.content.to_tool_result_content();
            blocks.iter().find_map(|b| match b {
                mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text.clone()),
                _ => None,
            })
        }
        _ => None,
    });
    let truncated_text = truncated_edit.expect("overflow must persist a ContextEdit truncating tc-big");
    assert!(
        truncated_text.len() < 400_000 && truncated_text.contains("during overflow recovery"),
        "kept ToolResult must actually be truncated: len={}",
        truncated_text.len()
    );
    assert!(session.context_savings_snapshot().saved_bytes() > 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn post_review_fixes_regressions() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel();

    // 1. drain_agent_signals_report_async clears state.fg_op_handle & fg_prep_had_mcp_refresh and restores draft before key
    let dummy_handle = tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    })
    .abort_handle();
    state.active_fg_op_gen = 7;
    state.fg_op_handle = Some(dummy_handle);
    state.fg_prep_had_mcp_refresh = true;
    state.last_prompt_text = Some("check @missing.txt".to_string());
    state.push_item(TranscriptItem::User("check @missing.txt".to_string()));
    agent_tx
        .send(AgentSignal::PrepFailed {
            op_generation: 7,
            message: "missing file".to_string(),
            restore_editor_text: Some("check @missing.txt".to_string()),
            had_mcp_refresh: false,
        })
        .unwrap();
    let _ = crate::events::drain_agent_signals_report_async(
        &mut agent_rx,
        &mut session,
        &mut state,
        &agent_tx,
        None,
        &mut false,
        &mut false,
    )
    .await;
    assert!(state.fg_op_handle.is_none());
    assert!(!state.fg_prep_had_mcp_refresh);
    let mut ed = Editor::new();
    assert!(crate::events::restore_pending_editor_text(&mut state, &mut ed));
    assert_eq!(ed.text(), "check @missing.txt");

    // 2. Stale PrepFailed (simulating panicked cancelled compaction/tree op) does not clear active busy turn
    state.active_fg_op_gen = 9;
    state.is_busy = true;
    agent_tx
        .send(AgentSignal::PrepFailed {
            op_generation: 8,
            message: "compaction panicked".to_string(),
            restore_editor_text: None,
            had_mcp_refresh: false,
        })
        .unwrap();
    let _ = crate::events::drain_agent_signals_report_async(
        &mut agent_rx,
        &mut session,
        &mut state,
        &agent_tx,
        None,
        &mut true,
        &mut false,
    )
    .await;
    assert!(state.is_busy, "stale PrepFailed panic must not clobber active turn");

    // 3. ThinkingEnd freezes thinking_elapsed before TurnEnded
    state.is_busy = false;
    state.clear_items();
    *mehh_ai::lock_recover(&state.turn_started_at) =
        Some(std::time::Instant::now() - std::time::Duration::from_millis(500));
    apply_agent_event(&mut state, &AgentEvent::AgentStart);
    let ast_partial = mehh_ai::AssistantMessage {
        content: Vec::new(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "test-model".to_string(),
        response_id: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        timestamp: 0,
    };
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageUpdate {
            message: ast_partial.clone(),
            assistant_message_event: AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: "reasoning".to_string(),
                partial: ast_partial.clone(),
            },
        },
    );
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageUpdate {
            message: ast_partial.clone(),
            assistant_message_event: AssistantMessageEvent::ThinkingEnd {
                content_index: 0,
                content: "reasoning".to_string(),
                partial: ast_partial,
            },
        },
    );
    let frozen_ms = *state.thinking_elapsed.lock().unwrap().get(&0).expect("frozen thinking elapsed");
    assert!(frozen_ms >= 400);
    // Simulate longer answer streaming before TurnEnded; thinking_elapsed must not be overwritten.
    *mehh_ai::lock_recover(&state.turn_started_at) =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(10));
    let mut running = true;
    crate::events::apply_signal_outcome(crate::events::SignalOutcome::TurnEnded, &mut state, &mut running);
    assert_eq!(state.thinking_elapsed.lock().unwrap().get(&0).copied(), Some(frozen_ms));
}

#[tokio::test]
async fn stale_startup_mcp_signal_is_ignored_and_duplicate_submit_is_rejected_while_connecting() {
    let dir = crate::TempTestDir::new("startup_mcp_gen_guard");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    session.set_api_key(Some("test-key".to_string()));
    let mut state = make_test_state();
    state.mcp_connecting = true;
    state.startup_mcp_generation = 1;
    state.pending_startup_prompt =
        Some(("first prompt".to_string(), "first prompt".to_string(), true));

    // Duplicate prompt while startup MCP already has a queued prompt must be rejected.
    let outcome = crate::events::handle_busy_submit_or_notice(
        "second prompt",
        false,
        false,
        false,
        &session,
        &mut state,
    )
    .await;
    assert!(matches!(outcome, crate::events::BusySubmitOutcome::Rejected));
    assert_eq!(
        state.pending_startup_prompt,
        Some(("first prompt".to_string(), "first prompt".to_string(), true))
    );

    // Simulate Esc/Ctrl+C advancing generation, then a stale generation=1 signal arrives.
    state.startup_mcp_generation = 2;
    state.mcp_connecting = false;
    state.pending_startup_prompt = None;
    let mut mcp_slot: Option<McpManager> = Some(McpManager::default());
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut turn_running = false;
    crate::events::apply_startup_mcp_signal(
        (1, Ok(McpManager::default())),
        &mut mcp_slot,
        &mut session,
        &mut state,
        &agent_tx,
        &mut turn_running,
    )
    .await;
    assert!(!turn_running, "stale startup MCP signal must not launch a turn");
    assert!(state.items.iter().all(|it| !matches!(
        it,
        TranscriptItem::System(s) if s.contains("MCP startup failed")
    )));
    if let Some(mgr) = mcp_slot {
        mgr.close_all().await;
    }

    // Switching sessions (/clear or /new) clears any queued startup prompt.
    state.pending_startup_prompt =
        Some(("stale prompt".to_string(), "stale prompt".to_string(), true));
    state.reset_transcript_metadata();
    assert!(state.pending_startup_prompt.is_none());
}

#[tokio::test]
async fn compaction_bounds_state_items_and_preserves_recent_items() {
    let dir = crate::TempTestDir::new("compact_bound_items");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    let mut state = make_test_state();
    for i in 0..350 {
        state.push_item(TranscriptItem::System(format!("entry-{i}")));
    }
    let kept_id = session.session.entries().first().map(|e| e.id.clone()).unwrap_or_default();
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let outcome = crate::events::handle_agent_signal_async(
        crate::events::AgentSignal::ManualCompacted(Box::new(
            crate::events::ManualCompactedPayload {
                op_generation: 0,
                prep: (kept_id, 1000),
                result: Ok("summary text".to_string()),
                cancelled: false,
                refreshed_api_key: None,
                revoked_providers: Vec::new(),
            },
        )),
        &mut session,
        &mut state,
        &agent_tx,
    )
    .await;
    assert!(matches!(outcome, crate::events::SignalOutcome::BackgroundEnded));
    assert!(
        state.items.len() <= crate::state::MAX_POST_COMPACTION_ITEMS,
        "compaction must bound transcript items, got {}",
        state.items.len()
    );
    assert_eq!(state.items.len(), state.items.revisions().len());
    assert!(
        matches!(state.items.last(), Some(TranscriptItem::System(s)) if s.contains("Compaction complete: summary text")),
        "compaction notice must stay at tail"
    );
}

#[test]
fn system_error_renders_with_error_color_and_401_429_recovery_hint() {
    let mut state = make_test_state();
    state.theme = Theme::dark();
    state.push_item(TranscriptItem::System(
        "Provider error: HTTP 401 unauthorized".to_string(),
    ));
    state.push_item(TranscriptItem::System(
        "Agent turn failed: 429 rate limit exceeded".to_string(),
    ));
    let session = make_test_session();
    let editor = Editor::new();
    let lines = render_interactive_frame(&state, &editor, &session, 100, 30);
    let joined = lines.join("\n");
    assert!(
        joined.contains(&state.theme.error),
        "error system notice must render in theme.error: {joined:?}"
    );
    assert!(
        joined.contains("Run /connect or /login, then /retry"),
        "401 notice must include auth recovery hint: {joined:?}"
    );
    assert!(
        joined.contains("Wait briefly, then run /retry"),
        "429 notice must include backoff recovery hint: {joined:?}"
    );
}

#[tokio::test]
async fn retry_command_replays_last_prompt_and_reports_empty_when_none() {
    let mut session = make_test_session();
    let mut state = make_test_state();

    let outcome = handle_slash_command("/retry", &mut session, &mut state, None).await;
    assert_eq!(outcome, SlashCommandOutcome::RetryLastPrompt);

    let err_msg = crate::events::prepare_retry_submission(&state).unwrap_err();
    assert!(err_msg.contains("Nothing to retry yet"), "{err_msg}");

    state.last_prompt_text = Some("Explain async cancellation".to_string());
    let (trimmed, submitted, expand_input) =
        crate::events::prepare_retry_submission(&state).unwrap();
    assert_eq!(trimmed, "Explain async cancellation");
    assert_eq!(submitted, "Explain async cancellation");
    assert!(
        expand_input,
        "a prompt sent without the // escape must retry with expansion enabled"
    );
}

#[tokio::test]
async fn unknown_single_slash_typo_warns_locally_while_skills_templates_paths_and_double_slash_pass() {
    let mut session = make_test_session();
    session.skills.push(mehh_coding_agent::skills::Skill {
        name: "refactor".to_string(),
        description: "Refactor code".to_string(),
        file_path: std::path::PathBuf::from("SKILL.md"),
        base_dir: std::path::PathBuf::from("."),
        disable_model_invocation: false,
        root_dir: None,
    });
    session.prompt_templates.push(mehh_coding_agent::PromptTemplate {
        name: "custom-template".to_string(),
        description: "Custom".to_string(),
        argument_hint: None,
        content: "Body".to_string(),
        file_path: std::path::PathBuf::from("custom.md"),
    });

    assert_eq!(
        crate::events::classify_non_builtin_slash_submission("/modle src/main.rs", &session),
        crate::events::NonBuiltinSlashAction::RejectUnknownCommand {
            cmd: "/modle".to_string(),
            suggestion: Some("/model"),
        }
    );
    assert_eq!(
        crate::events::classify_non_builtin_slash_submission("/zzzzzz", &session),
        crate::events::NonBuiltinSlashAction::RejectUnknownCommand {
            cmd: "/zzzzzz".to_string(),
            suggestion: None,
        }
    );
    assert_eq!(
        crate::events::classify_non_builtin_slash_submission("//foo bar", &session),
        crate::events::NonBuiltinSlashAction::SendLiteral("/foo bar".to_string())
    );
    assert_eq!(
        crate::events::classify_non_builtin_slash_submission("/usr/bin/env python", &session),
        crate::events::NonBuiltinSlashAction::PassThrough
    );
    assert_eq!(
        crate::events::classify_non_builtin_slash_submission("/skill:refactor arg", &session),
        crate::events::NonBuiltinSlashAction::PassThrough
    );
    assert_eq!(
        crate::events::classify_non_builtin_slash_submission("/custom-template arg", &session),
        crate::events::NonBuiltinSlashAction::PassThrough
    );
}

#[tokio::test]
async fn tools_command_renders_clean_empty_state_when_zero_tools() {
    let mut session = make_test_session();
    session.set_tools(Vec::new());
    let mut state = make_test_state();
    let outcome = handle_slash_command("/tools", &mut session, &mut state, None).await;
    assert_eq!(outcome, SlashCommandOutcome::Handled);
    assert!(
        matches!(state.items.last(), Some(TranscriptItem::System(s)) if s == "No active tools."),
        "expected clean zero-tools message, got {:?}",
        state.items.last()
    );
}

#[test]
fn prompt_history_persists_across_sessions_and_scrubs_login_secrets() {
    let dir = crate::TempTestDir::new("prompt_history_persist");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let _home = crate::HomeGuard::enter(&home, &_env_lock);

    assert!(crate::events::is_sensitive_prompt_entry("/login openai sk-123456"));
    assert!(crate::events::is_sensitive_prompt_entry("/connect openrouter key"));
    assert!(crate::events::is_sensitive_prompt_entry("mehh --api-key secret"));
    assert!(crate::events::is_sensitive_prompt_entry("sk-ant-api03-abcdef"));
    assert!(crate::events::is_sensitive_prompt_entry("AIzaSyDummyKey12345"));
    assert!(crate::events::is_sensitive_prompt_entry("ghp_1234567890abcdef"));
    assert!(crate::events::is_sensitive_prompt_entry("Authorization: Bearer tok123"));
    assert!(!crate::events::is_sensitive_prompt_entry("explain crates/mehh-tui/src/lib.rs"));

    crate::events::append_prompt_history("cargo test -p mehh-tui");
    crate::events::append_prompt_history("/login openai sk-123456");
    crate::events::append_prompt_history("sk-ant-api03-abcdef");
    crate::events::append_prompt_history("explain rust lifetimes");

    let loaded = crate::events::load_prompt_history();
    assert_eq!(
        loaded,
        vec![
            "cargo test -p mehh-tui".to_string(),
            "explain rust lifetimes".to_string(),
        ]
    );

    let mut ed = Editor::new();
    ed.history.push("/login openrouter sk-or-v1-secret".to_string());
    crate::events::scrub_sensitive_submission(&mut ed);
    assert!(ed.history.is_empty());

    ed.history.push("Authorization: Bearer secret-tok".to_string());
    crate::events::scrub_sensitive_submission(&mut ed);
    assert!(ed.history.is_empty());

    assert!(crate::events::is_sensitive_prompt_entry("API_KEY=sk-proj-123456"));
}

#[tokio::test]
async fn disable_model_invocation_skill_passes_typo_guard() {
    let mut session = make_test_session();
    session.skills.push(mehh_coding_agent::skills::Skill {
        name: "manual-only".to_string(),
        description: "Manual".to_string(),
        file_path: std::path::PathBuf::from("SKILL.md"),
        base_dir: std::path::PathBuf::from("."),
        disable_model_invocation: true,
        root_dir: None,
    });
    assert_eq!(
        crate::events::classify_non_builtin_slash_submission("/skill:manual-only", &session),
        crate::events::NonBuiltinSlashAction::PassThrough
    );
}

#[tokio::test]
async fn double_slash_skill_submission_is_literal_and_retry_stays_unexpanded() {
    let mut session = make_test_session();
    session.skills.push(mehh_coding_agent::skills::Skill {
        name: "manual-only".to_string(),
        description: "Manual".to_string(),
        file_path: std::path::PathBuf::from("SKILL.md"),
        base_dir: std::path::PathBuf::from("."),
        disable_model_invocation: true,
        root_dir: None,
    });
    assert_eq!(
        crate::events::classify_non_builtin_slash_submission("//skill:manual-only", &session),
        crate::events::NonBuiltinSlashAction::SendLiteral("/skill:manual-only".to_string())
    );

    // Launch stores the literal text with expansion off; /retry preparation
    // must replay both halves of that contract instead of re-enabling expansion.
    let mut state = make_test_state();
    state.last_prompt_text = Some("/skill:manual-only".to_string());
    state.last_prompt_expand_input = false;
    let (trimmed, submitted, expand_input) =
        crate::events::prepare_retry_submission(&state).unwrap();
    assert_eq!(trimmed, "/skill:manual-only");
    assert_eq!(submitted, "/skill:manual-only");
    assert!(
        !expand_input,
        "retry of a //-escaped prompt must not re-enable expansion"
    );
}

#[test]
fn apply_refreshed_session_key_routes_cross_provider_worker_key() {
    let mut session = make_test_session();
    session.model.provider = "anthropic".to_string();
    session.set_api_key(Some("sk-lead-ant".to_string()));
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(Model {
            id: "gpt-4.1-mini".to_string(),
            name: "GPT-4.1 Mini".to_string(),
            api: "openai-responses".to_string(),
            provider: "openai".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            context_window: 128_000,
            max_tokens: 4_096,
            ..Default::default()
        });
        lw.set_worker_api_key(Some("sk-old-worker".to_string()));
    }

    // Cross-provider key update routes strictly to worker_api_key without touching Lead key.
    crate::events::apply_refreshed_session_key(
        &mut session,
        Some(("openai".to_string(), Some("sk-new-worker".to_string()))),
    );
    assert_eq!(session.api_key.as_deref(), Some("sk-lead-ant"));
    assert_eq!(
        mehh_ai::lock_recover(&session.lead_worker)
            .worker_api_key
            .as_deref(),
        Some("sk-new-worker")
    );

    // Clearing cross-provider worker key sets worker_api_key to None without touching Lead key.
    crate::events::apply_refreshed_session_key(
        &mut session,
        Some(("openai".to_string(), None)),
    );
    assert_eq!(session.api_key.as_deref(), Some("sk-lead-ant"));
    assert_eq!(
        mehh_ai::lock_recover(&session.lead_worker).worker_api_key,
        None
    );

    // Unrelated provider does not overwrite either key.
    crate::events::apply_refreshed_session_key(
        &mut session,
        Some(("google".to_string(), Some("sk-google".to_string()))),
    );
    assert_eq!(session.api_key.as_deref(), Some("sk-lead-ant"));
    assert_eq!(
        mehh_ai::lock_recover(&session.lead_worker).worker_api_key,
        None
    );
}

#[tokio::test]
async fn interactive_compaction_tasks_fall_back_to_lead_when_worker_key_refresh_returns_none() {
    use mehh_coding_agent::{SessionEntry, SessionEntryKind};
    use mehh_ai::{now_ms, UserMessage};

    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _env_clear = ProviderEnvClearGuard::clear_all();
    let dir = crate::TempTestDir::new("interactive_worker_fallback");
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let auth_path = dir.path().join("auth.json");
    let models_path = dir.path().join("models.json");
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "anthropic": { "type": "api_key", "key": "sk-ant-refreshed" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(&models_path, r#"{"providers":{}}"#).unwrap();

    let lead_provider = Arc::new(mehh_ai::FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("## Goal\nLead manual summary"),
        mehh_ai::faux_assistant_message("## Goal\nLead overflow summary"),
        mehh_ai::faux_assistant_message("## Goal\nLead branch summary"),
        mehh_ai::faux_assistant_message("## Goal\nLead proactive summary"),
    ]));
    let worker_provider = Arc::new(mehh_ai::FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Should never reach worker"),
    ]));

    let mut lead_model = mehh_ai::faux_model();
    lead_model.id = "claude-lead".to_string();
    lead_model.provider = "anthropic".to_string();
    lead_model.api = "anthropic-messages".to_string();
    lead_model.base_url = "https://api.anthropic.com".to_string();
    lead_model.context_window = 200_000;

    let mut worker_model = mehh_ai::faux_model();
    worker_model.id = "gpt-worker".to_string();
    worker_model.provider = "openai".to_string();
    worker_model.api = "openai-responses".to_string();
    worker_model.base_url = "https://api.openai.com/v1".to_string();
    worker_model.context_window = 128_000;

    let mut sm = SessionManager::in_memory(dir.path());
    let u1 = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("x".repeat(800_000)),
            timestamp: now_ms(),
        }))
        .unwrap();
    let _u2 = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("recent message".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead_model,
        lead_provider.clone(),
        sm,
        Settings::default(),
        true,
    );
    session.set_config_paths(Some(auth_path.clone()), Some(models_path.clone()));
    session.set_api_key(Some("sk-ant-stale".to_string()));
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker_model);
        lw.worker_provider = Some(worker_provider.clone());
        // Simulate stale worker key in memory while auth.json/env has NO openai key.
        lw.set_worker_api_key(Some("sk-oai-stale".to_string()));
    }

    let prep = session.prepare_overflow_compaction().expect("prep");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // 1. start_manual_compaction -> falls back to Lead, refreshes Lead key, never calls Worker
    let h1 = crate::events::start_manual_compaction(
        &session,
        1,
        prep.clone(),
        None,
        Some(&auth_path),
        &tx,
    );
    match rx.recv().await.expect("manual signal") {
        AgentSignal::ManualCompacted(p) => {
            assert!(p.result.is_ok(), "expected Ok, got {:?}", p.result);
            assert_eq!(
                p.refreshed_api_key,
                Some(("anthropic".to_string(), Some("sk-ant-refreshed".to_string())))
            );
        }
        _ => panic!("expected ManualCompacted"),
    }
    drop(h1);

    // 2. start_overflow_compaction -> falls back to Lead, refreshes Lead key, never calls Worker
    let h2 = crate::events::start_overflow_compaction(Default::default(),
        &session,
        prep,
        Vec::new(),
        false,
        Some(&auth_path),
        &tx,
    );
    match rx.recv().await.expect("overflow signal") {
        AgentSignal::OverflowCompacted(p) => {
            assert!(p.result.is_ok(), "expected Ok, got {:?}", p.result);
            assert_eq!(
                p.refreshed_api_key,
                Some(("anthropic".to_string(), Some("sk-ant-refreshed".to_string())))
            );
        }
        _ => panic!("expected OverflowCompacted"),
    }
    drop(h2);

    // 3. start_tree_navigation -> falls back to Lead, refreshes Lead key, never calls Worker
    let branch_entries = vec![SessionEntry {
        id: "b1".to_string(),
        parent_id: None,
        timestamp: "2026-12-01T00:00:00Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("abandoned branch".to_string()),
                timestamp: now_ms(),
            }),
        },
    }];
    let h3 = crate::events::start_tree_navigation(
        &session,
        2,
        u1,
        None,
        branch_entries,
        Some(&auth_path),
        &tx,
    );
    match rx.recv().await.expect("tree nav signal") {
        AgentSignal::TreeNavigated(p) => {
            assert!(p.result.is_ok(), "expected Ok, got {:?}", p.result);
            assert_eq!(
                p.refreshed_api_key,
                Some(("anthropic".to_string(), Some("sk-ant-refreshed".to_string())))
            );
        }
        _ => panic!("expected TreeNavigated"),
    }
    drop(h3);

    // 4. start_turn_preparation -> proactive compaction falls back to Lead when worker key is None
    let h4 = crate::events::start_turn_preparation(
        &session,
        3,
        "hello".to_string(),
        "hello".to_string(),
        true,
        dir.path().to_path_buf(),
        None,
        Some(&auth_path),
        Vec::new(),
        &tx,
    );
    match rx.recv().await.expect("ready signal") {
        AgentSignal::ReadyForTurn(p) => {
            assert!(p.compaction.is_some(), "expected proactive compaction");
            assert!(p.warning.is_none(), "unexpected warning: {:?}", p.warning);
            assert_eq!(p.new_worker_api_key, Some(("openai".to_string(), None)));
        }
        _ => panic!("expected ReadyForTurn"),
    }
    drop(h4);

    assert!(
        worker_provider.recorded_requests().is_empty(),
        "worker provider must never be called when worker key refresh returns None"
    );
    let lead_reqs = lead_provider.recorded_requests();
    assert_eq!(lead_reqs.len(), 4);
    assert!(lead_reqs
        .iter()
        .all(|r| r.options.api_key.as_deref() == Some("sk-ant-refreshed")));
}

#[tokio::test]
async fn interactive_compaction_tasks_route_to_worker_when_keyed_and_fits() {
    use mehh_coding_agent::{SessionEntry, SessionEntryKind};
    use mehh_ai::{now_ms, UserMessage};

    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _env_clear = ProviderEnvClearGuard::clear_all();
    let dir = crate::TempTestDir::new("interactive_worker_routing");
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let auth_path = dir.path().join("auth.json");
    let models_path = dir.path().join("models.json");
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "anthropic": { "type": "api_key", "key": "sk-ant-lead" },
            "openai": { "type": "api_key", "key": "sk-oai-worker-fresh" }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(&models_path, r#"{"providers":{}}"#).unwrap();

    let lead_provider = Arc::new(mehh_ai::FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Should not use lead when worker fits"),
    ]));
    let worker_provider = Arc::new(mehh_ai::FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("## Goal\nWorker manual summary"),
        mehh_ai::faux_assistant_message("## Goal\nWorker overflow summary"),
        mehh_ai::faux_assistant_message("## Goal\nWorker branch summary"),
        mehh_ai::faux_assistant_message("## Goal\nWorker proactive summary"),
    ]));

    let mut lead_model = mehh_ai::faux_model();
    lead_model.id = "claude-lead".to_string();
    lead_model.provider = "anthropic".to_string();
    lead_model.api = "anthropic-messages".to_string();
    lead_model.base_url = "https://api.anthropic.com".to_string();
    lead_model.context_window = 200_000;

    let mut worker_model = mehh_ai::faux_model();
    worker_model.id = "gpt-worker".to_string();
    worker_model.provider = "openai".to_string();
    worker_model.api = "openai-responses".to_string();
    worker_model.base_url = "https://api.openai.com/v1".to_string();
    worker_model.context_window = 128_000;

    let mut sm = SessionManager::in_memory(dir.path());
    // Older message ~5k tokens (20k chars) + recent message ~180k tokens (720k chars) so proactive
    // compaction triggers against Lead's 200k window while summarized slice (~5k + 8192) fits Worker's 128k window.
    let u1 = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("y".repeat(20_000)),
            timestamp: now_ms(),
        }))
        .unwrap();
    let _u2 = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("z".repeat(720_000)),
            timestamp: now_ms(),
        }))
        .unwrap();

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead_model,
        lead_provider.clone(),
        sm,
        Settings::default(),
        true,
    );
    session.set_config_paths(Some(auth_path.clone()), Some(models_path.clone()));
    session.set_explicit_api_key(Some("sk-ant-explicit-lead".to_string()));
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker_model);
        lw.worker_provider = Some(worker_provider.clone());
        lw.set_worker_api_key(Some("sk-oai-stale".to_string()));
    }

    let prep = session.prepare_overflow_compaction().expect("prep");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    let h1 = crate::events::start_manual_compaction(
        &session,
        1,
        prep.clone(),
        None,
        Some(&auth_path),
        &tx,
    );
    match rx.recv().await.expect("manual signal") {
        AgentSignal::ManualCompacted(p) => {
            assert!(p.result.is_ok(), "expected Ok, got {:?}", p.result);
            assert_eq!(
                p.refreshed_api_key,
                Some(("openai".to_string(), Some("sk-oai-worker-fresh".to_string())))
            );
        }
        _ => panic!("expected ManualCompacted"),
    }
    drop(h1);

    let h2 = crate::events::start_overflow_compaction(Default::default(),
        &session,
        prep,
        Vec::new(),
        false,
        Some(&auth_path),
        &tx,
    );
    match rx.recv().await.expect("overflow signal") {
        AgentSignal::OverflowCompacted(p) => {
            assert!(p.result.is_ok(), "expected Ok, got {:?}", p.result);
            assert_eq!(
                p.refreshed_api_key,
                Some(("openai".to_string(), Some("sk-oai-worker-fresh".to_string())))
            );
        }
        _ => panic!("expected OverflowCompacted"),
    }
    drop(h2);

    let branch_entries = vec![SessionEntry {
        id: "b1".to_string(),
        parent_id: None,
        timestamp: "2026-12-01T00:00:00Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("abandoned branch".to_string()),
                timestamp: now_ms(),
            }),
        },
    }];
    let h3 = crate::events::start_tree_navigation(
        &session,
        2,
        u1,
        None,
        branch_entries,
        Some(&auth_path),
        &tx,
    );
    match rx.recv().await.expect("tree nav signal") {
        AgentSignal::TreeNavigated(p) => {
            assert!(p.result.is_ok(), "expected Ok, got {:?}", p.result);
            assert_eq!(
                p.refreshed_api_key,
                Some(("openai".to_string(), Some("sk-oai-worker-fresh".to_string())))
            );
        }
        _ => panic!("expected TreeNavigated"),
    }
    drop(h3);

    let h4 = crate::events::start_turn_preparation(
        &session,
        3,
        "hello".to_string(),
        "hello".to_string(),
        true,
        dir.path().to_path_buf(),
        None,
        Some(&auth_path),
        Vec::new(),
        &tx,
    );
    match rx.recv().await.expect("ready signal") {
        AgentSignal::ReadyForTurn(p) => {
            assert!(p.compaction.is_some(), "expected proactive compaction");
            assert_eq!(
                p.new_worker_api_key,
                Some(("openai".to_string(), Some("sk-oai-worker-fresh".to_string())))
            );
        }
        _ => panic!("expected ReadyForTurn"),
    }
    drop(h4);

    assert!(
        lead_provider.recorded_requests().is_empty(),
        "lead provider must not be called when worker fits and has key"
    );
    let worker_reqs = worker_provider.recorded_requests();
    assert_eq!(worker_reqs.len(), 4);
    assert!(worker_reqs
        .iter()
        .all(|r| r.options.api_key.as_deref() == Some("sk-oai-worker-fresh")));
}

#[tokio::test]
async fn interactive_submit_prunes_old_tool_results_before_start_turn_preparation() {
    use mehh_ai::{now_ms, ToolCall, ToolResultContentBlock, ToolResultMessage, UserMessage};

    let dir = crate::TempTestDir::new("interactive_submit_prune");
    let session_path = dir.path().join("session.jsonl");
    let mut model = mehh_ai::faux_model();
    model.context_window = 24_000;

    let mut sm = SessionManager::open_file(&session_path, dir.path()).unwrap();
    let mut ast = mehh_ai::faux_assistant_message("reading");
    ast.content.push(AssistantContentBlock::ToolCall(ToolCall {
        id: "c_old".to_string(),
        name: "read".to_string(),
        arguments: serde_json::Map::new(),
        arguments_error: None,
        thought_signature: None,
    }));
    sm.append_message(Message::Assistant(ast)).unwrap();
    let old_tr_id = sm
        .append_message(Message::ToolResult(ToolResultMessage {
            tool_call_id: "c_old".to_string(),
            tool_name: "read".to_string(),
            content: vec![ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: "z".repeat(72 * 1024),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: now_ms(),
        }))
        .unwrap();
    for i in 0..4 {
        sm.append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("tail message {i}")),
            timestamp: now_ms(),
        }))
        .unwrap();
    }

    let faux = Arc::new(mehh_ai::FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("Should skip LLM compaction"),
    ]));
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model,
        faux.clone(),
        sm,
        Settings::default(),
        false,
    );
    assert!(session.prepare_proactive_compaction().is_some());

    let mut state = make_test_state();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut turn_running = false;
    crate::events::launch_foreground_turn_with_expand(
        "next question".to_string(),
        "next question".to_string(),
        true,
        &mut session,
        &mut state,
        None,
        &tx,
        &mut turn_running,
    )
    .await;
    assert!(turn_running);

    match rx.recv().await.expect("ReadyForTurn signal") {
        AgentSignal::ReadyForTurn(p) => {
            assert!(
                p.compaction.is_none(),
                "proactive pruning before start_turn_preparation must skip LLM compaction when tokens drop below threshold"
            );
        }
        _ => panic!("expected ReadyForTurn"),
    }
    assert!(faux.recorded_requests().is_empty());
    assert!(
        session.session().entries().iter().any(|e| matches!(
            &e.kind,
            mehh_coding_agent::SessionEntryKind::ContextEdit { target_id, replacement: Some(_) }
                if target_id == &old_tr_id
        )),
        "old oversized tool result must receive a ContextEdit before start_turn_preparation"
    );
}

#[test]
fn incremental_streaming_markdown_falls_back_when_ref_link_arrives_in_tail() {
    let dark = Theme::load(Some("dark"));
    let prefix_doc = format!(
        "Paragraph one uses [link][r1] and continues with enough prose to exceed the incremental split threshold cleanly.\n\n{}",
        "Filler prose sentence for paragraph two. ".repeat(14)
    );
    assert!(prefix_doc.len() > 512);

    let mut cache: Option<crate::state::StreamingMarkdownPrefix> = None;
    let mut pos = 48usize;
    while pos <= prefix_doc.len() {
        while pos < prefix_doc.len() && !prefix_doc.is_char_boundary(pos) {
            pos += 1;
        }
        let partial = &prefix_doc[..pos];
        let (lines, next_cache) = crate::render::render_markdown_incremental_streaming(
            partial,
            &dark,
            72,
            cache.as_ref(),
            1,
        );
        assert_eq!(
            lines,
            mehh_tui::render_markdown(partial, &dark, 72),
            "streaming prefix mismatch at byte {pos}"
        );
        cache = next_cache;
        if pos == prefix_doc.len() {
            break;
        }
        pos = (pos + 64).min(prefix_doc.len());
    }
    let cached = cache.as_ref().expect("prefix lines must be cached before ref link arrives");
    assert!(cached.prefix_byte_len > 0);
    assert!(!cached.prefix_lines.is_empty());

    let full = format!("{prefix_doc}\n\n[r1]: https://example.com\n");
    let (final_lines, final_cache) = crate::render::render_markdown_incremental_streaming(
        &full,
        &dark,
        72,
        cache.as_ref(),
        1,
    );
    assert!(
        final_cache.is_none(),
        "tail reference-link definition must invalidate split cache"
    );
    assert_eq!(final_lines, mehh_tui::render_markdown(&full, &dark, 72));

    // Verify end-to-end through apply_agent_event(TextDelta) + render_interactive_frame.
    let dir = crate::TempTestDir::new("ref_link_tail_e2e");
    let session = make_test_session_in(dir.path().to_path_buf());
    let mut state = make_test_state();
    state.set_theme(dark.clone());
    let editor = Editor::new();
    let dummy_ast_msg = mehh_ai::faux_assistant_message("");

    apply_agent_event(
        &mut state,
        &AgentEvent::MessageStart {
            message: Message::Assistant(dummy_ast_msg.clone()),
        },
    );
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageUpdate {
            message: dummy_ast_msg.clone(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: prefix_doc,
                partial: dummy_ast_msg.clone(),
            },
        },
    );
    let _ = render_interactive_frame(&state, &editor, &session, 80, 24);
    assert!(state.streaming_append_only.is_some());

    apply_agent_event(
        &mut state,
        &AgentEvent::MessageUpdate {
            message: dummy_ast_msg.clone(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "\n\n[r1]: https://example.com\n".to_string(),
                partial: dummy_ast_msg,
            },
        },
    );
    let _ = render_interactive_frame(&state, &editor, &session, 80, 24);
    let cache_guard = state.transcript_cache.lock().unwrap();
    let entry = cache_guard[0].as_ref().expect("cached assistant entry");
    assert!(entry.streaming_md.is_none());
    let mut rendered_text_lines = entry.text_prefix_lines.to_vec();
    if entry.text_needs_sep {
        rendered_text_lines.push(String::new());
    }
    rendered_text_lines.extend(entry.text_tail_lines.iter().cloned());
    assert_eq!(rendered_text_lines, mehh_tui::render_markdown(&full, &dark, 79));
}

#[test]
fn incremental_streaming_markdown_unclosed_osc_escape_bypasses_fast_path() {
    let dir = crate::TempTestDir::new("osc_escape_fast_path");
    let session = make_test_session_in(dir.path().to_path_buf());
    let mut state = make_test_state();
    let editor = Editor::new();
    let dummy_ast_msg = mehh_ai::faux_assistant_message("");

    let clean_prefix = format!("{}\n\n", "Clean paragraph text before escape. ".repeat(14));
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageStart {
            message: Message::Assistant(dummy_ast_msg.clone()),
        },
    );
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageUpdate {
            message: dummy_ast_msg.clone(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: clean_prefix.clone(),
                partial: dummy_ast_msg.clone(),
            },
        },
    );
    let _ = render_interactive_frame(&state, &editor, &session, 80, 24);

    // Append an unclosed OSC escape, then close it in a subsequent delta.
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageUpdate {
            message: dummy_ast_msg.clone(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "Visible \x1b]8;;https://evil.example".to_string(),
                partial: dummy_ast_msg.clone(),
            },
        },
    );
    let _ = render_interactive_frame(&state, &editor, &session, 80, 24);

    apply_agent_event(
        &mut state,
        &AgentEvent::MessageUpdate {
            message: dummy_ast_msg.clone(),
            assistant_message_event: AssistantMessageEvent::TextDelta {
                content_index: 0,
                delta: "\x07link\x1b]8;;\x07 end.".to_string(),
                partial: dummy_ast_msg,
            },
        },
    );
    let _ = render_interactive_frame(&state, &editor, &session, 80, 24);

    let full_raw = match &state.items[0] {
        TranscriptItem::Assistant { text, .. } => text.clone(),
        other => panic!("expected Assistant item, got {other:?}"),
    };
    let clean_full = mehh_tui::sanitize_terminal_text(&full_raw, true);
    let expected = mehh_tui::render_markdown(&clean_full, &state.theme, 79);

    let cache = state.transcript_cache.lock().unwrap();
    let entry = cache[0].as_ref().unwrap();
    let mut got = entry.text_prefix_lines.to_vec();
    if entry.text_needs_sep {
        got.push(String::new());
    }
    got.extend(entry.text_tail_lines.iter().cloned());
    assert_eq!(got, expected);
}

#[test]
fn compact_cwd_cache_tracks_cwd_changes_and_sanitizes() {
    let dir1 = crate::TempTestDir::new("cwd_cache_one");
    let dir2 = crate::TempTestDir::new("cwd_cache_two");
    let mut session = make_test_session_in(dir1.path().to_path_buf());
    let mut state = make_test_state();
    state.push_item(TranscriptItem::User("hello".to_string()));
    let editor = Editor::new();

    let frame1 = render_interactive_frame(&state, &editor, &session, 80, 24);
    let first_cached = state.cached_compact_cwd.lock().unwrap().clone().expect("cwd cached");
    assert_eq!(first_cached.0, dir1.path());
    assert_eq!(first_cached.1, 14);
    assert_eq!(
        first_cached.2,
        mehh_tui::sanitize_terminal_text(&crate::compact_path(&session.cwd, 14), false)
    );
    let header1_plain = mehh_tui::strip_ansi(&frame1[0]);
    assert!(header1_plain.contains(&first_cached.2));

    session.cwd = dir2.path().to_path_buf();
    let frame2 = render_interactive_frame(&state, &editor, &session, 80, 24);
    let second_cached = state.cached_compact_cwd.lock().unwrap().clone().expect("cwd updated");
    assert_eq!(second_cached.0, dir2.path());
    assert_eq!(
        second_cached.2,
        mehh_tui::sanitize_terminal_text(&crate::compact_path(&session.cwd, 14), false)
    );
    let header2_plain = mehh_tui::strip_ansi(&frame2[0]);
    assert!(header2_plain.contains(&second_cached.2));
}

#[tokio::test]
async fn w0_3_cycle_model_hotkey_switches_records_entry_and_blocks_busy() {
    let dir = crate::TempTestDir::new("w0_3_cycle_model");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    session
        .session_mut()
        .append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("hi".into()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    let m1 = session.model.clone();
    let mut m2 = mehh_ai::faux_model();
    m2.id = "faux-second".to_string();
    m2.name = "Faux Second".to_string();
    session.set_scoped_models(vec![m1.clone(), m2.clone()]);
    let mut state = make_test_state();

    // Busy guard must block cycling.
    crate::events::handle_cycle_model_hotkey(&mut session, &mut state, true).await;
    assert_eq!(session.model.id, "test-model");
    assert!(
        state.items.iter().any(|it| matches!(it, TranscriptItem::System(s) if s.contains("Cannot switch models"))),
        "busy CycleModel must warn user"
    );

    // Idle cycling switches model and appends ModelChange.
    crate::events::handle_cycle_model_hotkey(&mut session, &mut state, false).await;
    assert_eq!(session.model.id, "faux-second");
    assert!(
        session.session().entries().iter().any(|e| matches!(
            &e.kind,
            mehh_coding_agent::session::SessionEntryKind::ModelChange { model_id, .. } if model_id == "faux-second"
        )),
        "CycleModel must record ModelChange on non-empty session"
    );

    let hotkeys = crate::commands::format_hotkeys(&Keybindings::default_bindings());
    assert!(hotkeys.to_ascii_lowercase().contains("alt+m"), "{hotkeys}");
}

#[tokio::test]
async fn w0_3_resume_slash_command_opens_by_id_or_prefix_and_import_checks_protected() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let dir = crate::TempTestDir::new("w0_3_resume_cmd");
    let home = dir.path().join("home");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let _home = crate::HomeGuard::enter(&home, &_env_lock);

    let custom_dir = dir.path().join("custom_sess");
    std::fs::create_dir_all(&custom_dir).unwrap();
    let mut target_mgr = SessionManager::create_file_in_dir(&custom_dir, &ws).unwrap();
    target_mgr
        .append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("target prompt".into()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    let target_id = target_mgr.session_id().to_string();
    let prefix = &target_id[..8.min(target_id.len())];

    let active_mgr = SessionManager::create_file_in_dir(&custom_dir, &ws).unwrap();
    let mut session = AgentSession::new(
        ws.clone(),
        mehh_ai::faux_model(),
        Arc::new(mehh_ai::FauxProvider::new()),
        active_mgr,
        Settings::default(),
    );
    let mut state = make_test_state();

    let out = crate::commands::handle_slash_command(
        &format!("/resume {prefix}"),
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert_eq!(out, SlashCommandOutcome::Handled);
    assert_eq!(session.session().session_id(), target_id);
}

#[tokio::test]
async fn w0_3_ready_for_turn_compaction_bounds_transcript_items() {
    let dir = crate::TempTestDir::new("w0_3_ready_bound");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    session
        .session_mut()
        .append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("msg1".into()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    let kept_id = session.session().entries()[0].id.clone();

    let mut state = make_test_state();
    for i in 0..350 {
        state.push_item(TranscriptItem::System(format!("item-{i}")));
    }
    let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
    let signal = crate::events::AgentSignal::ReadyForTurn(Box::new(
        crate::events::ReadyForTurnPayload {
            op_generation: state.active_fg_op_gen,
            prompt_text: "next".to_string(),
            blocks: Vec::new(),
            provider_name: "faux".to_string(),
            new_api_key: mehh_coding_agent::agent_session::ApiKeyRefreshOutcome::Skip,
            new_worker_api_key: None,
            new_auxiliary_api_key: None,
            compaction: Some(("compacted".to_string(), kept_id, 500)),
            worker_warning: None,
            warning: None,
            mcp_refresh_results: None,
            cancel: CancellationToken::new(),
        },
    ));
    let _ = crate::events::handle_agent_signal_async(signal, &mut session, &mut state, &agent_tx).await;
    assert!(
        state.items.len() <= crate::state::MAX_POST_COMPACTION_ITEMS,
        "ReadyForTurn compaction must bound state.items, got {}",
        state.items.len()
    );
}

#[test]
fn w0_3_tool_approval_hides_always_for_unscopeable_and_prep_failed_pops_past_system_msg() {
    let dir = crate::TempTestDir::new("w0_3_i5_m3");
    let session = make_test_session_in(dir.path().to_path_buf());
    let mut state = make_test_state();

    // I5: web_search cannot be auto-scoped -> only Allow once + Deny shown.
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let mut args = serde_json::Map::new();
    args.insert("query".into(), serde_json::json!("rust"));
    crate::events::apply_agent_signal(
        crate::events::AgentSignal::ToolApprovalRequest(Box::new(PendingApproval {
            tool_name: "web_search".into(),
            args,
            reason: "search".into(),
            preview: None,
            reply_tx: tx,
        })),
        &mut make_test_session_in(dir.path().to_path_buf()),
        &mut state,
    );
    let sel = state.selector.as_ref().expect("approval selector");
    let ids: Vec<&str> = sel.list.items.iter().map(|i| i.id.as_str()).collect();
    assert!(!ids.contains(&"allow_session"), "un-scopeable tool must not offer allow_session: {ids:?}");
    assert!(!ids.contains(&"always_allow"), "un-scopeable tool must not offer always_allow: {ids:?}");

    // M3: PrepFailed removes matching User bubble even when SystemMessage sits after it.
    let mut state2 = make_test_state();
    state2.last_prompt_text = Some("my prompt".to_string());
    state2.push_item(TranscriptItem::User("my prompt".to_string()));
    state2.push_item(TranscriptItem::System("async MCP notice".to_string()));
    let mut prep_failed = crate::events::AgentSignal::PrepFailed {
        op_generation: state2.active_fg_op_gen,
        message: "err".to_string(),
        restore_editor_text: Some("my prompt".to_string()),
        had_mcp_refresh: false,
    };
    let mut sess2 = session;
    crate::events::preprocess_prep_signal(&mut prep_failed, None, &mut sess2, &mut state2);
    assert!(
        !state2.items.iter().any(|it| matches!(it, TranscriptItem::User(u) if u == "my prompt")),
        "PrepFailed must remove matching User bubble past intervening SystemMessage"
    );
    assert!(
        state2.items.iter().any(|it| matches!(it, TranscriptItem::System(s) if s == "async MCP notice")),
        "PrepFailed must preserve intervening SystemMessage"
    );
}

#[tokio::test]
async fn ui_affordance_runtime_contract_slash_args_hotkeys_and_approvals() {
    // (a) Every command with argument autocomplete behaves differently with an arg vs no-arg.
    let dir = crate::TempTestDir::new("ui_affordance_contract");
    let home = dir.path().join("home");
    let ws = home.join("ws");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _home = crate::HomeGuard::enter(&home, &_env_lock);

    let settings_file = home.join(".mehh").join("agent").join("settings.json");
    let auth_file = home.join(".mehh").join("agent").join("auth.json");
    let mut session = make_test_session_in(ws.clone());
    session
        .session_mut()
        .append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("hi".into()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    let mut state = make_test_state();
    state.settings_file = Some(settings_file.clone());
    state.auth_file = Some(auth_file.clone());

    // Record a drifted edit transaction so `/undo` (blocked by drift) differs from `/undo --force` (reverts).
    let write_tool = session.tools().iter().find(|t| t.name() == "write").unwrap().clone();
    write_tool
        .execute(
            "w_contract",
            serde_json::json!({ "path": "drift_contract.txt", "content": "v1" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    std::fs::write(ws.join("drift_contract.txt"), "external_drift").unwrap();

    for (cmd, sample_arg) in [
        ("/thinking", "off"),
        ("/theme", "light"),
        ("/settings", "auto_compact off"),
        ("/model", "nonexistent-model-xyz"),
        ("/resume", "nonexistent-session-xyz"),
        ("/tree", "nonexistent-entry-xyz"),
        ("/mcp", "resources"),
        ("/connect", "openai"),
        ("/login", "openai sk-test-key"),
        ("/logout", "openai"),
        ("/undo", "--force"),
        ("/sandbox", "policy read-only"),
        ("/mode", "chat"),
    ] {
        // Check autocomplete produces candidates for this command
        let ac = crate::commands::slash_argument_candidates(cmd, " ", cmd.len() + 1, Some(&session), Some("dark"));
        assert!(ac.is_some(), "expected slash_argument_candidates for {cmd}");

        let mut st_noarg = make_test_state();
        st_noarg.settings_file = Some(settings_file.clone());
        st_noarg.auth_file = Some(auth_file.clone());
        let out_noarg = crate::commands::handle_slash_command(cmd, &mut session, &mut st_noarg, None).await;
        let mut st_arg = make_test_state();
        st_arg.settings_file = Some(settings_file.clone());
        st_arg.auth_file = Some(auth_file.clone());
        let out_arg = crate::commands::handle_slash_command(&format!("{cmd} {sample_arg}"), &mut session, &mut st_arg, None).await;
        assert!(
            out_noarg != out_arg
                || st_noarg.selector.as_ref().map(|s| s.kind)
                    != st_arg.selector.as_ref().map(|s| s.kind)
                || st_noarg.connect_provider_target != st_arg.connect_provider_target
                || st_noarg.items.len() != st_arg.items.len()
                || st_noarg.items.last() != st_arg.items.last(),
            "command {cmd} ignored argument '{sample_arg}'"
        );
    }

    assert!(settings_file.is_file(), "settings writes must target isolated temp HOME");
    assert_eq!(
        SettingsManager::load_file(&settings_file).unwrap().theme.as_deref(),
        Some("light")
    );

    // (b) ToolApprovalRequest shows `always_allow` iff `build_scoped_approval_rule` succeeds.
    let mut cases: Vec<(&str, serde_json::Map<String, serde_json::Value>)> = Vec::new();
    for (name, json_args) in [
        ("bash", serde_json::json!({"command": "cargo test"})),
        ("bash", serde_json::json!({"command": "echo hi && rm -rf /tmp/x"})),
        ("powershell", serde_json::json!({"command": "Get-ChildItem"})),
        ("read", serde_json::json!({"path": "."})),
        ("write", serde_json::json!({"path": "out.txt", "content": "x"})),
        ("edit", serde_json::json!({"path": "out.txt", "oldText": "a", "newText": "b"})),
        ("ls", serde_json::json!({})),
        ("find", serde_json::json!({"pattern": "*.rs"})),
        ("grep", serde_json::json!({"pattern": "fn"})),
        ("analyze", serde_json::json!({"path": "."})),
        ("undo_edit", serde_json::json!({})),
        ("web_fetch", serde_json::json!({"url": "https://example.com/page"})),
        ("web_search", serde_json::json!({"query": "rust"})),
        ("apply_patch", serde_json::json!({"patch": "*** Begin Patch\n*** End Patch\n"})),
        ("subagent", serde_json::json!({"task": "hi"})),
    ] {
        cases.push((name, json_args.as_object().unwrap().clone()));
    }
    for (tool_name, args) in cases {
        let mut st = make_test_state();
        st.settings_file = Some(settings_file.clone());
        st.auth_file = Some(auth_file.clone());
        let (tx, _rx) = tokio::sync::oneshot::channel();
        crate::events::apply_agent_signal(
            crate::events::AgentSignal::ToolApprovalRequest(Box::new(PendingApproval {
                tool_name: tool_name.to_string(),
                args: args.clone(),
                reason: "test".to_string(),
                preview: None,
                reply_tx: tx,
            })),
            &mut session,
            &mut st,
        );
        let sel = st.selector.as_ref().expect("approval selector");
        let offers_always = sel.list.items.iter().any(|i| i.id == "always_allow");
        let rule_res = crate::events::build_scoped_approval_rule(tool_name, &args, &session.cwd, true);
        assert_eq!(
            offers_always,
            rule_res.is_ok(),
            "ToolApprovalRequest always_allow ({offers_always}) diverged from build_scoped_approval_rule ({rule_res:?}) for {tool_name} args={args:?}"
        );
    }

    // (c) format_hotkeys advertises Alt+M and Ctrl+T.
    let hotkeys = crate::commands::format_hotkeys(&Keybindings::default_bindings());
    assert!(hotkeys.contains("alt+m"), "{hotkeys}");
    assert!(hotkeys.contains("ctrl+t"), "{hotkeys}");
    let _ = &mut state;
}

#[tokio::test]
async fn cross_provider_auxiliary_revocation_clears_key_via_turn_prep_and_manual_compaction() {
    use mehh_ai::{now_ms, UserMessage};

    let _env_lock = crate::ENV_MUTEX.lock().await;
    let _env_clear = ProviderEnvClearGuard::clear_all();
    let dir = crate::TempTestDir::new("interactive_aux_revoke");
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    let _home = crate::HomeGuard::enter(dir.path(), &_env_lock);

    let auth_path = dir.path().join("auth.json");
    let models_path = dir.path().join("models.json");
    std::fs::write(
        &models_path,
        serde_json::json!({
            "providers": {
                "openai": {
                    "api": "openai-responses",
                    "models": [
                        { "id": "aux-oai", "name": "Aux Oai", "contextWindow": 500000, "maxTokens": 4096 }
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "anthropic": { "type": "api_key", "key": "sk-ant-1" },
            "openai": { "type": "api_key", "key": "sk-oai-stale" }
        })
        .to_string(),
    )
    .unwrap();

    let lead_provider = Arc::new(mehh_ai::FauxProvider::with_responses(vec![
        mehh_ai::faux_assistant_message("turn ok"),
        mehh_ai::faux_assistant_message("## Goal\nLead manual summary"),
    ]));
    let mut lead_model = mehh_ai::faux_model();
    lead_model.id = "claude-lead".to_string();
    lead_model.provider = "anthropic".to_string();
    lead_model.api = "anthropic-messages".to_string();
    lead_model.base_url = "https://api.anthropic.com".to_string();
    lead_model.context_window = 200_000;

    let settings = Settings {
        auxiliary_model: Some("openai/aux-oai".to_string()),
        ..Default::default()
    };

    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        lead_model,
        lead_provider,
        SessionManager::in_memory(dir.path()),
        settings,
        true,
    );
    session.set_config_paths(Some(auth_path.clone()), Some(models_path.clone()));
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        Some("sk-oai-stale")
    );

    // Revoke cross-provider openai key while keeping/refreshing anthropic Lead key.
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "anthropic": { "type": "api_key", "key": "sk-ant-refreshed-1" }
        })
        .to_string(),
    )
    .unwrap();

    let mut state = make_test_state();
    state.auth_file = Some(auth_path.clone());
    state.models_file = Some(models_path.clone());
    state.discovered_models_file = Some(dir.path().join("discovered-models.json"));
    state.active_fg_op_gen = 1;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // 1. start_turn_preparation propagates new_auxiliary_api_key = Some(("openai", None))
    //    even when proactive_prep is None, and ReadyForTurn clears auxiliary_target.api_key.
    let h1 = crate::events::start_turn_preparation(
        &session,
        1,
        "hi".to_string(),
        "hi".to_string(),
        true,
        dir.path().to_path_buf(),
        None,
        Some(&auth_path),
        Vec::new(),
        &tx,
    );
    let ready = rx.recv().await.expect("ReadyForTurn signal");
    match &ready {
        AgentSignal::ReadyForTurn(p) => {
            assert_eq!(
                p.new_auxiliary_api_key,
                Some(("openai".to_string(), None)),
                "turn prep must emit cross-provider auxiliary revocation"
            );
            assert!(p.compaction.is_none());
        }
        other => panic!("expected ReadyForTurn, got {:?}", std::mem::discriminant(other)),
    }
    drop(h1);
    let _ = handle_agent_signal_async(ready, &mut session, &mut state, &tx).await;
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        None,
        "ReadyForTurn must clear revoked cross-provider auxiliary key"
    );
    assert_eq!(session.api_key.as_deref(), Some("sk-ant-refreshed-1"));

    while let Some(sig) = rx.recv().await {
        if matches!(sig, AgentSignal::Finished(_, _) | AgentSignal::Failed(_, _)) {
            break;
        }
    }

    // 2. start_manual_compaction retains revoked_providers even when Lead also resolves a new key.
    assert!(session.set_auxiliary_api_key_for_provider("openai", Some("sk-oai-stale-2".to_string())));
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "anthropic": { "type": "api_key", "key": "sk-ant-refreshed-2" }
        })
        .to_string(),
    )
    .unwrap();
    session
        .session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("x".repeat(800_000)),
            timestamp: now_ms(),
        }))
        .unwrap();
    session
        .session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("recent message".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let prep = session.prepare_overflow_compaction().expect("prep");

    state.active_fg_op_gen = 2;
    state.is_busy = true;
    let h2 = crate::events::start_manual_compaction(
        &session,
        2,
        prep,
        None,
        Some(&auth_path),
        &tx,
    );
    let manual = rx.recv().await.expect("ManualCompacted signal");
    match &manual {
        AgentSignal::ManualCompacted(p) => {
            assert!(p.result.is_ok(), "expected Ok, got {:?}", p.result);
            assert_eq!(p.revoked_providers, vec!["openai".to_string()]);
            assert_eq!(
                p.refreshed_api_key,
                Some(("anthropic".to_string(), Some("sk-ant-refreshed-2".to_string())))
            );
        }
        other => panic!(
            "expected ManualCompacted, got {:?}",
            std::mem::discriminant(other)
        ),
    }
    drop(h2);
    let _ = handle_agent_signal_async(manual, &mut session, &mut state, &tx).await;
    assert_eq!(
        session.auxiliary_target().and_then(|a| a.api_key).as_deref(),
        None,
        "ManualCompacted must clear revoked cross-provider auxiliary key even when Lead key refreshes"
    );
    assert_eq!(session.api_key.as_deref(), Some("sk-ant-refreshed-2"));
}

#[tokio::test]
async fn overflow_retry_streak_allows_bounded_multi_turn_compactions_in_signals() {
    let dir = crate::TempTestDir::new("overflow_streak_signals");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    for i in 0..8 {
        session
            .session_mut()
            .append_message(Message::User(mehh_ai::UserMessage {
                content: UserContent::Text(format!("prior {i} {}", "x".repeat(200))),
                timestamp: mehh_ai::now_ms(),
            }))
            .unwrap();
        session
            .session_mut()
            .append_message(Message::Assistant(mehh_ai::faux_assistant_message(format!(
                "ans {i} {}",
                "y".repeat(200)
            ))))
            .unwrap();
    }
    session.model.context_window = 200;

    let mut state = make_test_state();
    state.last_prompt_text = Some("go".to_string());
    state.last_prompt_content = Some((Arc::from("go"), Arc::from([])));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    let mut overflow_ast = mehh_ai::faux_assistant_message("");
    overflow_ast.stop_reason = StopReason::Error;
    overflow_ast.error_message = Some("prompt is too long: context_length_exceeded".to_string());

    // Retry #1: Case B turn-0+steering overflow triggers compaction retry
    let o1 = handle_agent_signal_async(
        AgentSignal::Finished(state.jobs.stamp, vec![
            Message::User(mehh_ai::UserMessage {
                content: UserContent::Text("go".to_string()),
                timestamp: mehh_ai::now_ms(),
            }),
            Message::Assistant(mehh_ai::faux_assistant_message("step 1")),
            Message::Assistant(overflow_ast.clone()),
        ]),
        &mut session,
        &mut state,
        &tx,
    )
    .await;
    assert_eq!(o1, SignalOutcome::RetryStarted, "1st overflow must retry");
    // Cancel spawned compaction handle; apply compaction directly so next overflow has entries.
    state.abort_turn_tasks();

    // Seed another oversized kept tool result for retry #2 (1-message Case B continuation overflow!)
    let mut ast_call = mehh_ai::faux_assistant_message("call");
    ast_call.content.push(AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
        id: "c_big_2".to_string(),
        name: "read".to_string(),
        arguments: serde_json::Map::new(),
        arguments_error: None,
        thought_signature: None,
    }));
    session.session_mut().append_message(Message::Assistant(ast_call)).unwrap();
    session
        .session_mut()
        .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "c_big_2".to_string(),
            tool_name: "read".to_string(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: "z".repeat(4_000),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();

    // Retry #2: 1-message immediate Case B continuation overflow must ALSO recover via truncation/compaction
    let o2 = handle_agent_signal_async(
        AgentSignal::Finished(state.jobs.stamp, vec![Message::Assistant(overflow_ast.clone())]),
        &mut session,
        &mut state,
        &tx,
    )
    .await;
    assert_eq!(
        o2,
        SignalOutcome::RetryStarted,
        "2nd overflow (1-message immediate continuation) must also retry within MAX_OVERFLOW_RETRIES"
    );
    state.abort_turn_tasks();

    // Seed oversized entry for retry #3
    let mut ast_call3 = mehh_ai::faux_assistant_message("call3");
    ast_call3.content.push(AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
        id: "c_big_3".to_string(),
        name: "read".to_string(),
        arguments: serde_json::Map::new(),
        arguments_error: None,
        thought_signature: None,
    }));
    session.session_mut().append_message(Message::Assistant(ast_call3)).unwrap();
    session
        .session_mut()
        .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "c_big_3".to_string(),
            tool_name: "read".to_string(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: "q".repeat(4_000),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();

    let o3 = handle_agent_signal_async(
        AgentSignal::Finished(state.jobs.stamp, vec![Message::Assistant(overflow_ast.clone())]),
        &mut session,
        &mut state,
        &tx,
    )
    .await;
    assert_eq!(o3, SignalOutcome::RetryStarted, "3rd consecutive overflow must retry");
    state.abort_turn_tasks();

    // Retry #4 exceeds MAX_OVERFLOW_RETRIES=3 -> must stop retrying and end turn.
    let o4 = handle_agent_signal_async(
        AgentSignal::Finished(state.jobs.stamp, vec![Message::Assistant(overflow_ast)]),
        &mut session,
        &mut state,
        &tx,
    )
    .await;
    assert_eq!(o4, SignalOutcome::TurnEnded, "4th consecutive overflow must stop");
}

#[tokio::test]
async fn launch_foreground_turn_forwards_pending_images_and_restores_on_prep_failure() {
    let dir = crate::TempTestDir::new("pending_images_turn_prep");
    let mut session = make_test_session_in(dir.path().to_path_buf());
    let mut state = make_test_state();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut turn_running = false;

    let png = b"\x89PNG\r\n\x1a\npayload".to_vec();
    state.push_pasted_png(png.clone()).unwrap();
    crate::events::launch_foreground_turn_with_expand(
        String::new(),
        String::new(),
        true,
        &mut session,
        &mut state,
        None,
        &tx,
        &mut turn_running,
    )
    .await;
    assert!(state.pending_images.is_empty());
    assert_eq!(state.pending_restore_images.len(), 1);
    assert!(
        state.last_prompt_text.is_none(),
        "placeholder label must not be stored in last_prompt_text"
    );
    assert!(
        matches!(state.items.last(), Some(TranscriptItem::User(u)) if u == "[1 image attached]")
    );
    match rx.recv().await.expect("ready signal") {
        AgentSignal::ReadyForTurn(p) => {
            assert!(p.prompt_text.is_empty());
            assert_eq!(p.blocks.len(), 1);
            match &p.blocks[0] {
                mehh_ai::UserContentBlock::Image(img) => {
                    assert_eq!(img.mime_type, "image/png");
                    assert_eq!(mehh_coding_agent::clipboard::base64_decode(&img.data).unwrap(), png);
                }
                other => panic!("expected Image block, got {other:?}"),
            }
        }
        other => panic!("expected ReadyForTurn, got {:?}", std::mem::discriminant(&other)),
    }

    // Verify /retry on an image-only turn replays empty text + image (never placeholder text).
    state.last_prompt_content = Some((
        std::sync::Arc::from(""),
        std::sync::Arc::from(vec![mehh_ai::UserContentBlock::Image(mehh_ai::ImageContent {
            data: mehh_coding_agent::clipboard::base64_encode(&png),
            mime_type: "image/png".to_string(),
        })]),
    ));
    assert_eq!(
        crate::events::prepare_retry_submission(&state).unwrap(),
        (String::new(), String::new(), false)
    );
    assert_eq!(crate::events::retry_images(&state).len(), 1);

    // Verify PrepFailed prepends restored images ahead of newly pasted images.
    let newer_png = b"\x89PNG\r\n\x1a\nnewer".to_vec();
    state.push_pasted_png(newer_png.clone()).unwrap();
    state.pending_restore_images = vec![mehh_ai::ImageContent {
        data: mehh_coding_agent::clipboard::base64_encode(&png),
        mime_type: "image/png".to_string(),
    }];
    state.active_fg_op_gen = 99;
    let mut prep_failed = AgentSignal::PrepFailed {
        op_generation: 99,
        message: "bad @file".to_string(),
        restore_editor_text: Some("@missing.txt".to_string()),
        had_mcp_refresh: false,
    };
    crate::events::preprocess_prep_signal(&mut prep_failed, None, &mut session, &mut state);
    let _ = handle_agent_signal_async(prep_failed, &mut session, &mut state, &tx).await;
    assert_eq!(state.pending_images.len(), 2, "newer pasted image must not be overwritten");
    assert_eq!(mehh_coding_agent::clipboard::base64_decode(&state.pending_images[0].data).unwrap(), png);
    assert_eq!(mehh_coding_agent::clipboard::base64_decode(&state.pending_images[1].data).unwrap(), newer_png);
    assert!(state.pending_restore_images.is_empty());

    // Verify PrepFailed with restore_editor_text: None still restores/clears pending_restore_images.
    state.pending_images.clear();
    state.pending_restore_images = vec![mehh_ai::ImageContent {
        data: mehh_coding_agent::clipboard::base64_encode(&png),
        mime_type: "image/png".to_string(),
    }];
    state.active_fg_op_gen = 100;
    let mut prep_failed_none = AgentSignal::PrepFailed {
        op_generation: 100,
        message: "auth failed".to_string(),
        restore_editor_text: None,
        had_mcp_refresh: false,
    };
    crate::events::preprocess_prep_signal(&mut prep_failed_none, None, &mut session, &mut state);
    let _ = handle_agent_signal_async(prep_failed_none, &mut session, &mut state, &tx).await;
    assert_eq!(state.pending_images.len(), 1);
    assert!(state.pending_restore_images.is_empty());

    // Verify cancelled ReadyForTurn clears pending_restore_images.
    state.pending_restore_images = vec![mehh_ai::ImageContent {
        data: mehh_coding_agent::clipboard::base64_encode(&png),
        mime_type: "image/png".to_string(),
    }];
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    state.active_fg_op_gen = 101;
    let _ = handle_agent_signal_async(
        AgentSignal::ReadyForTurn(Box::new(crate::events::ReadyForTurnPayload {
            op_generation: 101,
            prompt_text: String::new(),
            blocks: Vec::new(),
            provider_name: "faux".to_string(),
            new_api_key: mehh_coding_agent::agent_session::ApiKeyRefreshOutcome::Skip,
            new_worker_api_key: None,
            new_auxiliary_api_key: None,
            compaction: None,
            worker_warning: None,
            warning: None,
            mcp_refresh_results: None,
            cancel: cancelled,
        })),
        &mut session,
        &mut state,
        &tx,
    )
    .await;
    assert!(state.pending_restore_images.is_empty());
}

#[tokio::test]
async fn cleanup_input_approval_sequence() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let mut editor = Editor::new().with_prefix("> ");
    editor.set_text("user draft");
    let kb = Keybindings::default_bindings();
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel();

    let (reply1_tx, mut reply1_rx) = tokio::sync::oneshot::channel();
    let (reply2_tx, mut reply2_rx) = tokio::sync::oneshot::channel();

    // Send first approval via the real signal channel (approvals are serialized by ToolInspectionManager).
    agent_tx
        .send(AgentSignal::ToolApprovalRequest(Box::new(PendingApproval {
            tool_name: "bash".to_string(),
            args: serde_json::Map::new(),
            reason: "first approval".to_string(),
            preview: Some("echo 1".to_string()),
            reply_tx: reply1_tx,
        })))
        .unwrap();

    // Drain first approval.
    let _ = crate::events::drain_agent_signals_report_async(
        &mut agent_rx,
        &mut session,
        &mut state,
        &agent_tx,
        None,
        &mut false,
        &mut false,
    )
    .await;
    assert!(state.has_tool_approval());
    assert!(state.approval_first_rendered_at.is_none());

    // Paste before first frame must trigger RenderApprovalGuard and leave draft intact.
    let paste_out = crate::events::process_paste_after_drain(
        "should not paste",
        &session,
        &mut state,
        &mut editor,
        &agent_tx,
        false,
    );
    assert_eq!(paste_out, crate::events::PasteDispatch::RenderApprovalGuard);
    assert_eq!(editor.text(), "user draft");
    assert!(reply1_rx.try_recv().is_err());

    // Key before first frame and < 250ms must be ignored.
    assert!(!crate::events::handle_tool_approval_key("y", &kb, &mut session, &mut state).await);
    state.approval_first_rendered_at = Some(std::time::Instant::now());
    assert!(!crate::events::handle_tool_approval_key("y", &kb, &mut session, &mut state).await);
    assert!(reply1_rx.try_recv().is_err());

    // After >= 250ms, approve request 1 explicitly.
    state.approval_first_rendered_at =
        Some(std::time::Instant::now() - Duration::from_millis(300));
    assert!(crate::events::handle_tool_approval_key("y", &kb, &mut session, &mut state).await);
    assert_eq!(reply1_rx.try_recv().ok(), Some(true));
    assert!(reply2_rx.try_recv().is_err());
    assert!(!state.has_tool_approval());

    // Enqueue second approval back-to-back and drain it.
    agent_tx
        .send(AgentSignal::ToolApprovalRequest(Box::new(PendingApproval {
            tool_name: "bash".to_string(),
            args: serde_json::Map::new(),
            reason: "second approval".to_string(),
            preview: Some("echo 2".to_string()),
            reply_tx: reply2_tx,
        })))
        .unwrap();
    let _ = crate::events::drain_agent_signals_report_async(
        &mut agent_rx,
        &mut session,
        &mut state,
        &agent_tx,
        None,
        &mut false,
        &mut false,
    )
    .await;
    assert!(state.has_tool_approval());
    assert!(
        state.approval_first_rendered_at.is_none(),
        "second approval must reset render timestamp"
    );
    assert_eq!(
        crate::events::process_paste_after_drain(
            "ignored",
            &session,
            &mut state,
            &mut editor,
            &agent_tx,
            false,
        ),
        crate::events::PasteDispatch::RenderApprovalGuard
    );
    assert_eq!(editor.text(), "user draft");
    assert!(reply2_rx.try_recv().is_err());

    // Mouse click before first frame and < 250ms must not approve request 2.
    state.click_regions.lock().unwrap().push(crate::state::ClickRegion {
        row: 2,
        col_start: 0,
        col_end: 10,
        action: crate::state::ClickAction::ApproveToolChoice("allow_once".to_string()),
    });
    let mut wheel = WheelScrollAccelerator::new(mehh_tui::WheelScrollLines::Auto, false);
    let click = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 2,
        row: 2,
        modifiers: crossterm::event::KeyModifiers::NONE,
    };
    let _ = crate::events::handle_mouse_event_with_mcp(
        click,
        &mut session,
        &mut state,
        &mut editor,
        &mut wheel,
        &kb,
        &agent_tx,
        None,
    )
    .await;
    assert!(reply2_rx.try_recv().is_err());

    state.approval_first_rendered_at = Some(std::time::Instant::now());
    let _ = crate::events::handle_mouse_event_with_mcp(
        click,
        &mut session,
        &mut state,
        &mut editor,
        &mut wheel,
        &kb,
        &agent_tx,
        None,
    )
    .await;
    assert!(reply2_rx.try_recv().is_err());

    // Approve/deny second request explicitly after >= 250ms.
    state.approval_first_rendered_at =
        Some(std::time::Instant::now() - Duration::from_millis(300));
    assert!(crate::events::handle_tool_approval_key("n", &kb, &mut session, &mut state).await);
    assert_eq!(reply2_rx.try_recv().ok(), Some(false));
    assert_eq!(editor.text(), "user draft");
}

#[tokio::test]
async fn dc_handoff_offline() {
    use mehh_coding_agent::compaction::{
        SUMMARIZATION_PROMPT, SUMMARIZATION_PROMPT_GUIDED, UPDATE_SUMMARIZATION_PROMPT,
        UPDATE_SUMMARIZATION_PROMPT_GUIDED,
    };
    use mehh_coding_agent::post_edit_check::L1Outcome;
    use mehh_coding_agent::session::SessionEntryKind;

    // 1. Compare fresh & update summarization prompts between Minimal (legacy) and Guided (Task 18).
    assert!(!SUMMARIZATION_PROMPT.contains("## Rejected Hypotheses"));
    assert!(!SUMMARIZATION_PROMPT.contains("## Verification Status"));
    assert!(!UPDATE_SUMMARIZATION_PROMPT.contains("## Rejected Hypotheses"));
    assert!(!UPDATE_SUMMARIZATION_PROMPT.contains("## Verification Status"));
    assert!(SUMMARIZATION_PROMPT_GUIDED.contains("## Rejected Hypotheses"));
    assert!(SUMMARIZATION_PROMPT_GUIDED.contains("## Verification Status"));
    assert!(UPDATE_SUMMARIZATION_PROMPT_GUIDED.contains("## Rejected Hypotheses"));
    assert!(UPDATE_SUMMARIZATION_PROMPT_GUIDED.contains("## Verification Status"));

    // 2. Branching active-path isolation, deterministic sections, `/handoff` zero LLM calls,
    //    untrusted secret isolation, and switch cleanup.
    let dir = crate::TempTestDir::new("dc_handoff_offline_int");
    let mehh_dir = dir.path().join(".mehh");
    std::fs::create_dir_all(&mehh_dir).unwrap();
    let secret = "sk-proj-TOPSECRET1234567890ABCDEF";
    std::fs::write(dir.path().join(".mehh/MOIM.md"), format!("# MOIM\n{secret}\n")).unwrap();

    let untrusted = crate::commands::collect_handoff_seed_async(
        dir.path(),
        false,
        Some("manual note".to_string()),
        Some(format!("## Rejected Hypotheses\n- {secret}")),
    )
    .await;
    assert!(!untrusted.contains(secret), "untrusted seed leaked secret: {untrusted}");
    assert!(untrusted.contains("untrusted"), "{untrusted}");

    let provider = Arc::new(mehh_ai::FauxProvider::new());
    let mut model = mehh_ai::faux_standard_model();
    model.context_window = 24_000;
    model.max_tokens = 2_000;
    let mut session = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        model.clone(),
        provider.clone(),
        SessionManager::in_memory(dir.path()),
        Settings {
            harness_profile: Some(mehh_coding_agent::settings::HarnessProfile::Guided),
            ..Settings::default()
        },
        true,
    );

    // Build a two-branch session tree: sibling stale branch vs active branch compaction.
    let root_id = session
        .session_mut()
        .append_entry(SessionEntryKind::Message {
            message: Message::User(mehh_ai::UserMessage {
                content: mehh_ai::UserContent::Text("root user".into()),
                timestamp: 1,
            }),
        })
        .unwrap();
    let _stale_branch_comp = session
        .session_mut()
        .append_entry(SessionEntryKind::Compaction {
            summary: "## Goal\nOld\n\n## Rejected Hypotheses\n- stale branch hypothesis\n\n## Verification Status\n- Direct tests: Passed".to_string(),
            first_kept_entry_id: root_id.clone(),
            tokens_before: 100,
        })
        .unwrap();
    session.session_mut().branch_from(&root_id).unwrap();
    let u_active = session
        .session_mut()
        .append_entry(SessionEntryKind::Message {
            message: Message::User(mehh_ai::UserMessage {
                content: mehh_ai::UserContent::Text("active branch work ".repeat(400)),
                timestamp: 2,
            }),
        })
        .unwrap();
    let _a_active = session
        .session_mut()
        .append_entry(SessionEntryKind::Message {
            message: Message::Assistant(mehh_ai::faux_assistant_message(
                "assistant active work ".repeat(500),
            )),
        })
        .unwrap();
    let _active_comp = session
        .session_mut()
        .append_entry(SessionEntryKind::Compaction {
            summary: "## Goal\nActive\n\n## Rejected Hypotheses\n- active branch hypothesis\n\n## Verification Status\n- Level 1 toolchain check: Passed".to_string(),
            first_kept_entry_id: u_active.clone(),
            tokens_before: 500,
        })
        .unwrap();
    // Append additional large turns after compaction so all three compaction paths have work.
    for t in 0..4 {
        let _ = session
            .session_mut()
            .append_entry(SessionEntryKind::Message {
                message: Message::User(mehh_ai::UserMessage {
                    content: mehh_ai::UserContent::Text(format!("turn {t} {}", "u".repeat(6_000))),
                    timestamp: 10 + t,
                }),
            })
            .unwrap();
        let _ = session
            .session_mut()
            .append_entry(SessionEntryKind::Message {
                message: Message::Assistant(mehh_ai::faux_assistant_message(
                    format!("resp {t} {}", "a".repeat(6_000)),
                )),
            })
            .unwrap();
    }

    {
        let mut st = mehh_ai::lock_recover(&session.verification);
        st.record_l1_status(Some(true), Some(L1Outcome::Passed));
        st.test_outcome = Some(mehh_coding_agent::verification_state::TestRunOutcome::Failed);
        st.record_rejected_hypotheses(vec!["wrong cache key in session_search".to_string()]);
    }
    let first = session.handoff_sections_snapshot();
    let second = session.handoff_sections_snapshot();
    assert_eq!(first, second);
    assert!(first.contains("## Rejected Hypotheses"));
    assert!(first.contains("## Verification Status"));
    assert!(first.contains("active branch hypothesis"), "{first}");
    assert!(!first.contains("stale branch hypothesis"), "{first}");
    assert!(first.contains("Level 1 toolchain check: Passed"), "{first}");
    assert!(first.contains("Direct tests: Failed"), "{first}");

    // Minimal profile keeps compaction_handoff_options() disabled.
    let minimal_sess = AgentSession::new_with_trust(
        dir.path().to_path_buf(),
        mehh_ai::faux_frontier_model(),
        provider.clone(),
        SessionManager::in_memory(dir.path()),
        Settings::default(),
        true,
    );
    assert!(minimal_sess.compaction_handoff_options().is_none());

    // Exercise all three tasks.rs compaction paths (manual, overflow, proactive).
    for _ in 0..3 {
        provider.add_response(mehh_ai::faux_assistant_message("## Goal\nCompacted summary\n\n## Rejected Hypotheses\n- active branch hypothesis\n\n## Verification Status\n- Direct tests: Failed"));
    }
    let prep = session.prepare_overflow_compaction().expect("prep for compaction");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let _hm = crate::events::start_manual_compaction(&session, 1, prep.clone(), None, None, &tx);
    let _manual_sig = rx.recv().await.expect("manual signal");
    let _ho = crate::events::start_overflow_compaction(Default::default(), &session, prep, Vec::new(), false, None, &tx);
    let _overflow_sig = rx.recv().await.expect("overflow signal");
    let _hp = crate::events::start_turn_preparation(
        &session,
        2,
        "next".to_string(),
        "next".to_string(),
        false,
        dir.path().to_path_buf(),
        None,
        None,
        Vec::new(),
        &tx,
    );
    let _prep_sig = rx.recv().await.expect("proactive prep signal");

    let comp_reqs = provider.recorded_requests();
    assert_eq!(comp_reqs.len(), 3, "expected 3 compaction provider calls");
    for req in &comp_reqs {
        let prompt_txt = match &req.context.messages[0] {
            Message::User(u) => match &u.content {
                mehh_ai::UserContent::Text(t) => t.as_str(),
                _ => "",
            },
            _ => "",
        };
        if mehh_coding_agent::verification_state::handoff_sync_enabled() {
            assert!(
                prompt_txt.contains("<verified-task-state>")
                    && prompt_txt.contains("## Rejected Hypotheses")
                    && prompt_txt.contains("## Verification Status"),
                "compaction call missing verified task state: {prompt_txt}"
            );
        } else {
            assert!(
                !prompt_txt.contains("<verified-task-state>"),
                "non-handoff build must not inject verified-task-state in compaction call"
            );
        }
    }

    // Now test `/handoff` offline: must make ZERO provider calls and reset old state on child.
    let before_handoff_calls = provider.recorded_requests().len();
    let mut state = make_test_state();
    let outcome = crate::commands::handle_slash_command(
        "/handoff continue fixing test",
        &mut session,
        &mut state,
        None,
    )
    .await;
    assert!(matches!(outcome, SlashCommandOutcome::Handled));
    let after_handoff_calls = provider.recorded_requests().len();
    assert_eq!(after_handoff_calls - before_handoff_calls, 0, "provider_calls during /handoff must be 0");

    let child_entries = session.session.active_path_entries();
    assert_eq!(child_entries.len(), 1);
    let seed_text = match &child_entries[0].kind {
        SessionEntryKind::CustomMessage {
            custom_type,
            content: mehh_ai::UserContent::Text(t),
            ..
        } => {
            assert_eq!(custom_type, "handoff_seed");
            t.clone()
        }
        other => panic!("expected handoff_seed CustomMessage, got {other:?}"),
    };
    if mehh_coding_agent::verification_state::handoff_sync_enabled() {
        assert!(seed_text.contains("## Rejected Hypotheses"), "{seed_text}");
        assert!(seed_text.contains("## Verification Status"), "{seed_text}");
        assert!(seed_text.contains("Direct tests: Failed"), "{seed_text}");
    } else {
        assert!(!seed_text.contains("Direct tests: Failed"), "{seed_text}");
    }
    // Session switch must NOT reuse parent's live VerificationState beyond explicit seed.
    let post_switch_snap = session.handoff_sections_snapshot();
    assert!(post_switch_snap.contains("Level 1 toolchain check: Unknown"), "{post_switch_snap}");
    assert!(post_switch_snap.contains("Direct tests: Unknown"), "{post_switch_snap}");
    assert!(!post_switch_snap.contains("wrong cache key"), "{post_switch_snap}");
}

#[tokio::test]
async fn toggle_side_rail_hotkey_and_open_jobs_click_dispatch() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let kb = Keybindings::default_bindings();
    assert!(state.side_rail_visible);
    assert!(crate::events::dispatch_ui_toggle_hotkey("alt+l", &kb, &mut state, &session));
    assert!(!state.side_rail_visible);
    assert!(crate::events::dispatch_ui_toggle_hotkey("alt+l", &kb, &mut state, &session));
    assert!(state.side_rail_visible);
    assert!(!crate::events::dispatch_ui_toggle_hotkey("x", &kb, &mut state, &session));
    assert!(state.side_rail_visible);

    // Clicking an OpenJobs region dispatches through handle_mouse_event_inner and opens Jobs modal.
    state.click_regions.lock().unwrap().push(crate::ClickRegion {
        row: 2,
        col_start: 100,
        col_end: 106,
        action: ClickAction::OpenJobs,
    });
    let click = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 102,
        row: 2,
        modifiers: crossterm::event::KeyModifiers::NONE,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (dirty, _) = crate::events::handle_mouse_event_inner(
        click,
        &mut session,
        &mut state,
        &mut Editor::new(),
        &mut WheelScrollAccelerator::default(),
        &kb,
        &tx,
    )
    .await;
    assert!(dirty);
    assert_eq!(
        state.selector.as_ref().map(|s| s.kind),
        Some(SelectorKind::Jobs)
    );
}

#[tokio::test]
async fn inspect_and_diff_rejections_emit_notices_and_consume_pasted() {
    use crate::events::{handle_busy_submit_or_notice, BusySubmitOutcome};
    let mut session = make_test_session();
    let mut state = make_test_state();

    for cmd in ["/diff", "/inspect"] {
        // Busy pasted keeps sticky pasted flag on Rejected and emits notice (mirrors /jobs).
        state.clear_items();
        state.jobs.pasted = true;
        assert_eq!(
            handle_busy_submit_or_notice(cmd, false, true, false, &session, &mut state).await,
            BusySubmitOutcome::Rejected
        );
        assert!(state.jobs.pasted, "{cmd} busy rejection must keep pasted sticky");
        assert!(
            state.items.iter().any(|i| matches!(i, TranscriptItem::System(t) if t.contains(&format!("Pasted {cmd} is ignored")))),
            "{cmd} missing paste notice: {:?}", state.items
        );

        // Busy pending approval rejects with notice and consumes stale pasted flag.
        state.clear_items();
        state.jobs.pasted = false;
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
        state.pending_approval = Some(PendingApproval {
            tool_name: "bash".into(),
            args: serde_json::Map::new(),
            reason: "test".into(),
            preview: None,
            reply_tx,
        });
        assert_eq!(
            handle_busy_submit_or_notice(cmd, false, true, false, &session, &mut state).await,
            BusySubmitOutcome::Rejected
        );
        assert!(
            state.items.iter().any(|i| matches!(i, TranscriptItem::System(t) if t.contains("pending tool approval"))),
            "{cmd} missing approval notice: {:?}", state.items
        );
        state.pending_approval = None;

        // Busy open selector rejects with notice.
        state.clear_items();
        state.selector = Some(Selector {
            kind: SelectorKind::Jobs,
            list: SelectList::new(vec![], 5),
            settings_list: None,
        });
        assert_eq!(
            handle_busy_submit_or_notice(cmd, false, true, false, &session, &mut state).await,
            BusySubmitOutcome::Rejected
        );
        assert!(
            state.items.iter().any(|i| matches!(i, TranscriptItem::System(t) if t.contains("open panel"))),
            "{cmd} missing selector notice: {:?}", state.items
        );
        state.selector = None;

        // Idle handle_slash_command consumes pasted flag and emits notice.
        state.clear_items();
        state.jobs.pasted = true;
        assert_eq!(
            handle_slash_command(cmd, &mut session, &mut state, None).await,
            SlashCommandOutcome::Handled
        );
        assert!(!state.jobs.pasted, "{cmd} idle slash command must consume pasted flag");
        assert!(
            state.items.iter().any(|i| matches!(i, TranscriptItem::System(t) if t.contains(&format!("Pasted {cmd} is ignored")))),
            "{cmd} idle missing paste notice: {:?}", state.items
        );

        // Idle pending approval emits notice.
        state.clear_items();
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
        state.pending_approval = Some(PendingApproval {
            tool_name: "bash".into(),
            args: serde_json::Map::new(),
            reason: "test".into(),
            preview: None,
            reply_tx,
        });
        assert_eq!(
            handle_slash_command(cmd, &mut session, &mut state, None).await,
            SlashCommandOutcome::Handled
        );
        assert!(
            state.items.iter().any(|i| matches!(i, TranscriptItem::System(t) if t.contains("pending tool approval"))),
            "{cmd} idle missing approval notice: {:?}", state.items
        );
        state.pending_approval = None;

        // Idle open selector emits notice.
        state.clear_items();
        state.selector = Some(Selector {
            kind: SelectorKind::Jobs,
            list: SelectList::new(vec![], 5),
            settings_list: None,
        });
        assert_eq!(
            handle_slash_command(cmd, &mut session, &mut state, None).await,
            SlashCommandOutcome::Handled
        );
        assert!(
            state.items.iter().any(|i| matches!(i, TranscriptItem::System(t) if t.contains("open panel"))),
            "{cmd} idle missing selector notice: {:?}", state.items
        );
        state.selector = None;
    }
}

#[tokio::test]
async fn rail_toggle_invalidates_layout_and_subcommands_are_case_insensitive() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    // Simulate a rendered frame with the rail visible.
    state
        .last_render_layout
        .store(crate::state::RAIL_LAYOUT_BIT, std::sync::atomic::Ordering::Relaxed);

    assert_eq!(
        handle_slash_command("/rail OFF", &mut session, &mut state, None).await,
        SlashCommandOutcome::Handled
    );
    assert!(!state.side_rail_visible);
    assert!(!state.rail_pinned);

    // Consecutive toggles before a frame render must actually toggle.
    state.toggle_rail();
    assert!(state.side_rail_visible);
    assert!(state.rail_pinned);
    state.toggle_rail();
    assert!(!state.side_rail_visible);
    assert!(!state.rail_pinned);

    assert_eq!(
        handle_slash_command("/rail ON", &mut session, &mut state, None).await,
        SlashCommandOutcome::Handled
    );
    assert!(state.side_rail_visible);
    assert!(state.rail_pinned);

    assert_eq!(
        handle_slash_command("/rail AUTO", &mut session, &mut state, None).await,
        SlashCommandOutcome::Handled
    );
    assert!(state.side_rail_visible);
    assert!(!state.rail_pinned);
}

#[test]
fn message_end_ignores_non_finite_cost() {
    let mut state = make_test_state();
    state.total_cost = 0.0;
    for total in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.25] {
        let mut msg = mehh_ai::faux_assistant_message("ok");
        msg.usage = Usage {
            cost: UsageCost {
                total,
                ..Default::default()
            },
            ..Default::default()
        };
        apply_agent_event(
            &mut state,
            &AgentEvent::MessageEnd {
                message: Message::Assistant(msg),
            },
        );
    }
    assert!(state.total_cost.is_finite());
    assert!((state.total_cost - 0.25).abs() < 1e-12);
}

#[test]
fn handle_connect_input_paste_caps_at_modal_text_max_bytes_utf8_safe() {
    let mut state = make_test_state();
    state.connect_input = Some(ConnectInputState {
        kind: ConnectInputKind::ApiKey {
            provider: "openai".to_string(),
            display_name: "OpenAI".to_string(),
        },
        value: "a".repeat(crate::events::MODAL_TEXT_MAX_BYTES - 1),
        masked: true,
        error: Some("prev".to_string()),
    });
    // A 2-byte UTF-8 char must not fit in 1 remaining byte and must not panic or overflow.
    assert!(!handle_connect_input_paste("éé", &mut state));
    assert_eq!(
        state.connect_input.as_ref().unwrap().value.len(),
        crate::events::MODAL_TEXT_MAX_BYTES - 1
    );

    // Clear and paste > MODAL_TEXT_MAX_BYTES of multibyte UTF-8.
    state.connect_input.as_mut().unwrap().value.clear();
    let long_utf8 = "é".repeat(crate::events::MODAL_TEXT_MAX_BYTES);
    assert!(handle_connect_input_paste(&long_utf8, &mut state));
    let val = &state.connect_input.as_ref().unwrap().value;
    assert!(val.len() <= crate::events::MODAL_TEXT_MAX_BYTES);
    assert!(val.len() % 2 == 0);
    assert!(state.connect_input.as_ref().unwrap().error.is_none());
}

#[test]
fn tool_execution_update_truncates_output_preview_line_at_utf8_boundary() {
    let mut state = make_test_state();
    state.push_item(TranscriptItem::ToolCall {
        id: "call-1".to_string(),
        name: "bash".to_string(),
        status: "running".to_string(),
        is_error: false,
        args_summary: "cat big".to_string(),
        output_preview: Vec::new(),
        diff: None,
        duration_ms: None,
    });
    let long_line = format!("{}é{}", "x".repeat(4095), "y".repeat(200));
    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionUpdate {
            tool_call_id: "call-1".to_string(),
            tool_name: "bash".to_string(),
            args: serde_json::Map::new(),
            partial_result: mehh_agent::AgentToolResult {
                content: vec![mehh_ai::ToolResultContentBlock::Text(
                    mehh_ai::TextContent {
                        text: long_line,
                        text_signature: None,
                    },
                )],
                is_error: Some(false),
                ..Default::default()
            },
        },
    );
    let preview = match &state.items[0] {
        TranscriptItem::ToolCall { output_preview, .. } => output_preview,
        _ => panic!("expected ToolCall"),
    };
    assert_eq!(preview.len(), 1);
    assert_eq!(preview[0].len(), 4095, "2-byte 'é' crossing 4096 must not split");
}


