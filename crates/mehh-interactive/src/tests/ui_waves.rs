use super::*;

#[tokio::test]
async fn search_copy_and_attachments() {
    let (mut session, mut state, mut editor) = demo();
    let code = "```rust\nfn main() {\n    println!(\"MehhCat\");\n}\n```\n~~~txt\nhello\n~~~";
    assert_eq!(crate::commands::code_block(code, 2), Some("hello\n"));
    assert_eq!(crate::commands::code_block("```\ntail", 1), None);
    state.push_item(TranscriptItem::User("Viết ví dụ Rust cho MehhCat.".into()));
    state.push_item(TranscriptItem::Assistant {
        thinking: "MehhCat private".into(),
        text: code.into(),
    });
    handle_slash_command("/find mehhcat", &mut session, &mut state, None).await;
    assert!(
        matches!(state.items.last(), Some(TranscriptItem::System(s)) if s.contains("2 matches") && !s.contains("private"))
    );
    editor.set_text("Kiểm tra @src/main.rs ");
    state.pending_images.push(mehh_ai::ImageContent {
        mime_type: "image/png".into(),
        data: mehh_coding_agent::clipboard::base64_encode(
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x05\0\0\0\x02\xd0",
        ),
    });
    let text = capture("wave5", &session, &state, &editor);
    assert!(text.contains("1280×720") && text.contains("File ref"));
}

#[test]
fn notify_only_when_unfocused() {
    let mut state = make_test_state();
    let mut running = true;
    crate::events::apply_signal_outcome(SignalOutcome::TurnEnded, &mut state, &mut running);
    assert!(state.pending_terminal_sequences.is_empty());
    state.terminal_focused = false;
    running = true;
    crate::events::apply_signal_outcome(SignalOutcome::TurnEnded, &mut state, &mut running);
    assert_eq!(
        state.pending_terminal_sequences.pop_front().as_deref(),
        Some("\x07")
    );
}

#[test]
fn theme_gallery() {
    let (session, mut state, editor) = demo();
    for name in [
        "catppuccin-mocha",
        "tokyo-night",
        "dracula",
        "nord",
        "gruvbox",
        "oled-black",
    ] {
        let theme = Theme::from_name(name);
        assert_eq!(theme.name, name);
        assert_ne!(theme.accent, Theme::dark().accent);
        state.theme = theme;
        let text = capture(name, &session, &state, &editor);
        assert!(text.contains("Mehhcode"));
    }
}
#[tokio::test]
async fn session_browser_preview() {
    let dir = crate::TempTestDir::new("sessions_wave");
    let root = dir.path().join("sessions");
    std::fs::create_dir_all(&root).unwrap();
    let mut session = make_test_session_in(dir.path().join("Mehhcode"));
    let mut manager = SessionManager::create_file_in_dir(&root, &session.cwd).unwrap();
    manager
        .append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
            content: UserContent::Text("Review the terminal renderer".into()),
            timestamp: 1,
        }))
        .unwrap();
    let mut msg = mehh_ai::faux_assistant_message("done");
    msg.usage.cost.total = 0.012;
    manager.append_message(Message::Assistant(msg)).unwrap();
    let entries = mehh_coding_agent::session::list_sessions_in_dir(&root).unwrap();
    assert_eq!(entries[0].assistant_cost_micros, Some(12000));
    session.session = manager;
    let mut state = make_test_state();
    state.theme = Theme::from_name("tokyo-night");
    crate::commands::open_session_switcher(&session, &mut state).await;
    let text = capture("wave4", &session, &state, &Editor::new());
    assert!(text.contains("Review the terminal") && text.contains("$0.0120"));
}

#[test]
fn agent_usage_is_scoped_to_active_child() {
    let (session, mut state, editor) = demo();
    let control = session.subagent_control();
    control.register("a".into(), "coding".into(), CancellationToken::new());
    let mut answer = mehh_ai::faux_assistant_message("ok");
    answer.usage.output = 42;
    control.record_answer("a", &answer);
    crate::jobs::open(&mut state, &session);
    let frame = capture("agent", &session, &state, &editor);
    assert!(frame.contains("42 tok") && frame.contains(&answer.model));
    control.unregister("a");
    assert!(control.list().is_empty());
}

#[test]
fn dashboard_and_palette() {
    let (session, mut state, mut editor) = demo();
    editor.history = vec!["/settings private_value".into()];
    editor.set_text("/");
    crate::update_autocomplete_with_context(&mut editor, "/", &session.cwd, Some(&session), None);
    let plain = capture("palette", &session, &state, &editor);
    assert!(
        plain.contains("Commands") && plain.contains("Recent") && !plain.contains("private_value")
    );
    editor.clear_autocomplete();
    editor.set_text("");
    state.is_busy = true;
    state.push_item(TranscriptItem::User(
        "Tách phần đọc file và kiểm tra lỗi song song.".into(),
    ));
    for (id, mode) in [("01", "research"), ("02", "coding")] {
        session
            .subagent_control()
            .register(id.into(), mode.into(), CancellationToken::new());
        let mut answer = mehh_ai::faux_assistant_message("ok");
        answer.model = if id == "01" { "GLM-5" } else { "GLM-4.7" }.into();
        answer.usage.output = if id == "01" { 384 } else { 625 };
        answer.usage.cost.total = 0.002;
        session.subagent_control().record_answer(id, &answer);
    }
    crate::jobs::open(&mut state, &session);
    let text = capture("wave3", &session, &state, &editor);
    assert!(text.contains("384 tok") && text.contains("$0.0020"));
    assert!(
        text.contains("Lead")
            && text.contains("GLM-5")
            && text.contains("├─")
            && text.contains("└─")
    );
}
#[test]
fn turn_status() {
    let (session, mut state, editor) = demo();
    state.push_item(TranscriptItem::User("edit".into()));
    state.branch_label = Some("main".into());
    state.turn_edits = (8, 3);
    state.total_output_tokens = 128;
    let now = std::time::Instant::now();
    *state.turn_started_at.lock().unwrap() = Some(now);
    *state.turn_completed_at.lock().unwrap() = Some(now + Duration::from_secs(2));
    let text = capture("status", &session, &state, &editor);
    assert!(text.contains("git main") && text.contains("64.0 tok/s") && text.contains("+8"));
}

#[test]
fn approval_and_input() {
    let (session, mut state, mut editor) = demo();
    editor.set_text("Kiểm tra module này\nvà chạy test.");
    let plain = capture("input", &session, &state, &editor);
    assert!(plain.contains("2 lines") && plain.contains("ctx "));
    let (reply_tx, _rx) = tokio::sync::oneshot::channel();
    state.pending_approval = Some(PendingApproval {
        tool_name: "bash".into(),
        args: serde_json::json!({"command":"cargo test -p mehh-tui --lib"})
            .as_object()
            .unwrap()
            .clone(),
        reason: "Run the terminal regression suite".into(),
        preview: Some("cargo test -p mehh-tui --lib".into()),
        reply_tx,
    });
    state.selector = Some(Selector {
        kind: SelectorKind::ToolApproval,
        list: SelectList::new(
            vec![
                SelectItem::new("allow_once", "Allow once (y/Enter)"),
                SelectItem::new("deny", "Deny (n/Esc)"),
            ],
            6,
        ),
        settings_list: None,
    });
    let text = capture("wave2", &session, &state, &editor);
    assert!(text.contains("Shell command") && text.contains("cargo test"));
    assert!(state
        .click_regions
        .lock()
        .unwrap()
        .iter()
        .all(|r| matches!(r.action, ClickAction::ApproveToolChoice(_))));
}
#[test]
fn output_toggle_invalidates_cache() {
    let (session, mut state, editor) = demo();
    let tool = TranscriptItem::ToolCall {
        id: "r".into(),
        name: "read".into(),
        status: "completed".into(),
        args_summary: "lib.rs".into(),
        output_preview: vec!["line-a".into(), "line-b".into(), "line-c".into()],
        is_error: false,
        diff: None,
        duration_ms: None,
    };
    state.push_item(tool.clone());
    let render = |s: &InteractiveState| {
        mehh_tui::strip_ansi(&render_interactive_frame(s, &editor, &session, 88, 22).join("\n"))
    };
    assert!(render(&state).contains("Alt+O"));
    state.push_item(tool);
    assert!(render(&state).contains("├─"));
    state.tools_expanded = true;
    assert!(render(&state).contains("line-c"));
}

fn demo() -> (AgentSession, InteractiveState, Editor) {
    let mut session = make_test_session();
    session.cwd = PathBuf::from("D:/Mehhcode");
    session.model.name = "GLM-5".into();
    let mut state = make_test_state();
    state.theme = Theme::dark();
    let editor = Editor::new()
        .with_prefix(" ❯ ")
        .with_placeholder("Ask Mehhcode…");
    (session, state, editor)
}

fn capture(
    name: &str,
    session: &AgentSession,
    state: &InteractiveState,
    editor: &Editor,
) -> String {
    let lines = render_interactive_frame(state, editor, session, 92, 22);
    assert_eq!(lines.len(), 22);
    assert!(lines.iter().all(|l| mehh_tui::visible_width(l) <= 92));
    println!("\nMEHHCAT {}", serde_json::json!([name, 92, 22, lines]));
    mehh_tui::strip_ansi(&lines.join("\n"))
}

#[test]
fn tool_tree_and_diff() {
    let (session, mut state, editor) = demo();
    state.push_item(TranscriptItem::User(
        "Đổi tên biến và kiểm tra các chỗ gọi.".into(),
    ));
    for name in ["read", "grep", "edit"] {
        state.push_item(TranscriptItem::ToolCall {
            id: name.into(), name: name.into(), status: "completed".into(),
            args_summary: "src/auth.rs".into(), is_error: false, duration_ms: Some(18),
            output_preview: vec![],
            diff: (name == "edit").then(|| "@@ -42,2 +42,2 @@\n fn verify() {\n-    validate(token);\n+    validate(access_token);".into()),
        });
    }
    state.is_busy = true;
    let text = capture("wave1", &session, &state, &editor);
    for marker in ["├─", "└─", "+1", "−1", "43", "Thinking"] {
        assert!(text.contains(marker), "{marker}");
    }
}
