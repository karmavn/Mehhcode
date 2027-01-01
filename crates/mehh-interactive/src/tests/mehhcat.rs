use super::*;

#[test]
fn mehhcat_does_not_assume_selected_provider_is_connected() {
    let mut session = make_test_session();
    session.model.provider = "unconfigured".into();
    session.api_key = None;
    let mut state = make_test_state();
    state.connected_provider_count = 1;
    let lines = render_interactive_frame(&state, &Editor::new(), &session, 88, 24);
    let text = mehh_tui::strip_ansi(&lines.join("\n"));
    assert!(text.contains("Test Model") && !text.contains("● Test Model"));
}

#[test]
fn mehhcat_parallel_tool_has_priority_until_the_last_tool_finishes() {
    let session = make_test_session();
    let mut state = make_test_state();
    state.is_busy = true;
    for (i, status) in ["running", "completed"].into_iter().enumerate() {
        state.push_item(TranscriptItem::ToolCall {
            id: i.to_string(),
            name: "read".into(),
            status: status.into(),
            is_error: false,
            args_summary: String::new(),
            output_preview: vec![],
            diff: None,
            duration_ms: None,
        });
    }
    let render =
        |s: &InteractiveState| render_interactive_frame(s, &Editor::new(), &session, 88, 24);
    assert!(render(&state)[0].contains("=o_o="));
    if let Some(TranscriptItem::ToolCall { status, .. }) = state.item_mut(0) {
        *status = "completed".into();
    }
    assert!(render(&state)[0].contains("=-w-="));
}

#[test]
fn mehhcat_unicode_click_regions_and_narrow_footer() {
    let mut session = make_test_session();
    session.model.name = "mèo 🐈 模型".repeat(8);
    let state = make_test_state();
    let editor = Editor::new();
    for width in [40, 52, 79, 80, 100, 144] {
        let frame = render_interactive_frame(&state, &editor, &session, width, 24);
        let footer = mehh_tui::strip_ansi(&frame[23]);
        assert!(
            footer.contains("ctx ") && footer.contains('%') && footer.contains("/help"),
            "{footer}"
        );
        assert!(frame
            .iter()
            .all(|line| mehh_tui::visible_width(line) <= width));
        let regions = state.click_regions.lock().unwrap();
        for (action, needle) in [
            (ClickAction::OpenModePicker, "[auto]"),
            (ClickAction::OpenSettings, "/settings"),
        ] {
            if width < 52 && action == ClickAction::OpenSettings {
                continue;
            }
            let region = regions.iter().find(|r| r.action == action).unwrap();
            let line = mehh_tui::strip_ansi(&frame[region.row]);
            let (before, _) = line.split_once(needle).unwrap();
            assert_eq!(region.col_start, mehh_tui::visible_width(before));
            assert_eq!(region.col_end - region.col_start, needle.len());
        }
        if width >= 52 {
            let model_region = regions
                .iter()
                .find(|r| r.action == ClickAction::OpenModelPicker)
                .unwrap_or_else(|| panic!("missing OpenModelPicker region at width {width}"));
            let line = mehh_tui::strip_ansi(&frame[model_region.row]);
            assert!(
                model_region.col_start < model_region.col_end && model_region.col_end <= width,
                "invalid model region {model_region:?} at width {width}: {line}"
            );
            let before = mehh_tui::slice_by_column(&line, 0, model_region.col_start);
            assert!(before.ends_with("    "), "width={width} before={before:?} line={line:?}");
            let clicked = mehh_tui::slice_by_column(&line, model_region.col_start, model_region.col_end);
            assert!(clicked.starts_with("mèo"), "width={width} clicked={clicked:?} line={line:?}");
            let after_end = mehh_tui::slice_by_column(
                &line,
                model_region.col_end,
                mehh_tui::visible_width(&line),
            );
            assert!(after_end.starts_with("..."), "width={width} after_end={after_end:?} line={line:?}");
        }
    }
}

#[test]
fn mehhcat_welcome_exact_52x17_breakpoint() {
    let session = make_test_session();
    let state = make_test_state();
    let editor = Editor::new();
    for ((width, height), expect_welcome) in [((52, 17), true), ((51, 17), false), ((52, 16), false)] {
        let frame = render_interactive_frame(&state, &editor, &session, width, height);
        assert_eq!(frame.len(), height);
        assert!(frame.iter().all(|row| mehh_tui::visible_width(row) <= width));
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert_eq!(
            plain.contains("▄▄         ▄▄"),
            expect_welcome,
            "size=({width}, {height}):\n{plain}"
        );
    }
}

/// Offline visual check. Print real ANSI frames without configuring a provider.
#[test]
#[ignore = "manual MehhCat terminal preview"]
fn mehhcat_preview() {
    let mut session = make_test_session();
    session.cwd = PathBuf::from("D:/Mehhcode");
    session.model.provider = "zai".into();
    session.model.name = "GLM-5".into();
    session.configure_workflow(mehh_coding_agent::workflow::WorkflowConfig {
        base: mehh_coding_agent::workflow::Workflow::Adaptive,
        ..Default::default()
    });
    let mut state = make_test_state();
    state.connected_provider_count = 1;
    let editor = Editor::new()
        .with_prefix(" ❯ ")
        .with_placeholder("Ask Mehhcode…");
    let show = |name, state: &InteractiveState, w, h| {
        let frame = render_interactive_frame(state, &editor, &session, w, h);
        assert_eq!(frame.len(), h);
        assert!(frame.iter().all(|row| mehh_tui::visible_width(row) <= w));
        println!("MEHHCAT {}", serde_json::json!([name, w, h, frame]));
    };
    state.theme = Theme::light();
    show("light", &state, 64, 18);
    state.theme = Theme::dark();
    for (step, name) in [(0, "welcome"), (1, "blink"), (3, "ears"), (7, "nap")] {
        state.cat_frame = step;
        show(name, &state, 88, 20);
    }
    state.cat_frame = 0;
    state.push_item(TranscriptItem::User(
        "Thêm MehhCat vào màn hình chào.".into(),
    ));
    state.push_item(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "Mình sẽ kiểm tra giao diện ở cả terminal rộng và hẹp.".into(),
    });
    for (name, args, status) in [
        ("read", "crates/mehh-interactive/src/render.rs", "completed"),
        (
            "edit",
            "crates/mehh-interactive/src/render/mehhcat.rs",
            "completed",
        ),
        (
            "bash",
            "cargo test -p mehh-interactive --lib mehhcat",
            "running",
        ),
    ] {
        state.push_item(TranscriptItem::ToolCall {
            id: name.into(),
            name: name.into(),
            status: status.into(),
            is_error: false,
            args_summary: args.into(),
            output_preview: vec![],
            diff: None,
            duration_ms: (status == "completed").then_some(12),
        });
    }
    state.is_busy = true;
    state.loader.label = "Running tests".into();
    show("working", &state, 88, 20);
}

#[test]
fn mehhcat_onboarding_keeps_the_provider_picker_in_front() {
    let mut session = make_test_session();
    session.model.provider = "offline".into();
    let mut state = make_test_state();
    state.connected_provider_count = 0;
    state.selector = Some(Selector {
        kind: SelectorKind::Login,
        list: SelectList::new(vec![SelectItem::new("local", "Local provider")], 6),
        settings_list: None,
    });
    for (w, h) in [(88, 24), (42, 14)] {
        let lines = render_interactive_frame(&state, &Editor::new(), &session, w, h);
        let text = mehh_tui::strip_ansi(&lines.join("\n"));
        assert!(
            text.contains("Local provider") && text.contains("Connect Provider"),
            "{text}"
        );
        assert_eq!(text.contains("▄▄         ▄▄"), w >= 80, "{text}");
        assert!(!text.contains("Quick start"));
    }
}

#[test]
fn mehhcat_idle_animation_settles_and_stops() {
    let session = make_test_session();
    let mut state = make_test_state();
    let editor = Editor::new();
    let frame = |s: &InteractiveState| render_interactive_frame(s, &editor, &session, 80, 24);
    let first = frame(&state);
    for (step, marker) in [(1, "██▄▄███▄▄████"), (3, "▄█         ▄▄"), (7, "z Z")]
    {
        state.cat_frame = step;
        let next = frame(&state);
        assert!(next.join("\n").contains(marker));
        assert_eq!(first.len(), next.len());
        assert!(next.iter().all(|line| mehh_tui::visible_width(line) <= 80));
    }
    assert_eq!(crate::render::mehhcat::next_delay(&state, &editor), None);
    state.reset_transcript_metadata();
    assert_eq!(first, frame(&state));
    assert!(crate::render::mehhcat::next_delay(&state, &editor).is_some());
}

#[test]
fn mehhcat_compact_face_follows_agent_and_keeps_draft() {
    let session = make_test_session();
    let mut state = make_test_state();
    let mut editor = Editor::new();
    editor.set_text("kiểm tra mèo");
    state.push_item(TranscriptItem::User("run checks".into()));
    let check = |s: &InteractiveState, face: &str| {
        let frame = render_interactive_frame(s, &editor, &session, 100, 24);
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(
            plain.contains(face) && plain.contains("kiểm tra mèo"),
            "{plain}"
        );
        assert!(!plain.contains("▄▄         ▄▄"));
        assert!(plain.contains("─"), "elevated composer hairline missing: {plain}");
    };
    check(&state, "=.w.=");
    state.is_busy = true;
    check(&state, "=-w-=");
    state.push_item(TranscriptItem::ToolCall {
        id: "t".into(),
        name: "read".into(),
        status: "running".into(),
        is_error: false,
        args_summary: "README.md".into(),
        output_preview: vec![],
        diff: None,
        duration_ms: None,
    });
    check(&state, "=o_o=");
    state.is_busy = false;
    state.push_item(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "Done".into(),
    });
    check(&state, "=^w^=");
    state.last_turn_error = Some("failed".into());
    check(&state, "=;w;=");
}

#[test]
fn mehhcat_compact_header_preserves_mode_and_dark_palette_can_be_disabled() {
    let session = make_test_session();
    let mut state = make_test_state();
    state.theme = Theme::dark().with_color_profile(mehh_tui::ColorProfile::None);
    let editor = Editor::new();
    for (w, h) in [(40, 12), (80, 24)] {
        let plain = render_interactive_frame(&state, &editor, &session, w, h).join("\n");
        assert!(!plain.contains("\x1b["), "{plain}");
        assert!(
            plain.contains("[auto]") && plain.contains("Test Model"),
            "{plain}"
        );
        if w == 40 {
            assert!(plain.contains("=.w.="));
        }
    }
}

#[test]
fn mehhcat_welcome_is_responsive_and_uses_live_session() {
    let mut session = make_test_session();
    session.configure_workflow(mehh_coding_agent::workflow::WorkflowConfig {
        base: mehh_coding_agent::workflow::Workflow::Adaptive,
        ..Default::default()
    });
    let mut state = make_test_state();
    let editor = Editor::new().with_placeholder("Ask Mehhcode");
    for (width, height) in [(100, 24), (80, 24), (56, 18), (40, 14), (28, 10)] {
        let frame = render_interactive_frame(&state, &editor, &session, width, height);
        assert_eq!(frame.len(), height);
        assert!(frame
            .iter()
            .all(|row| mehh_tui::visible_width(row) <= width));
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(plain.contains("Ask Mehhcode"));
        if width >= 56 {
            for text in [
                "▄▄         ▄▄",
                "███▄     ▄███",
                "█████████████",
                "██ ▀███▀ ████",
                "█████▄███████",
                "▀█████████▀",
                "Mehhcode",
                "Adaptive",
                "Test Model",
                "/sessions",
                "/settings",
                "/connect",
            ] {
                assert!(plain.contains(text), "missing {text} at {width}\n{plain}");
            }
        } else {
            assert!(!plain.contains("▄▄         ▄▄"));
        }
    }
    session.model.provider = "offline".into();
    state.connected_provider_count = 0;
    let frame = render_interactive_frame(&state, &editor, &session, 80, 24);
    let plain = mehh_tui::strip_ansi(&frame.join("\n"));
    assert!(plain.contains("No provider connected") && plain.contains("/connect"));
    assert!(!plain.contains("Test Model"));
}

#[test]
fn mehhcat_wide_welcome_surface_elevated_is_symmetric_at_120_cols() {
    let session = make_test_session();
    let mut state = make_test_state();
    state.set_theme(Theme::dark());
    let editor = Editor::new().with_placeholder("Ask Mehhcode…");
    let frame = render_interactive_frame(&state, &editor, &session, 120, 24);
    let bg = state.theme.surface_elevated.as_str();
    assert!(!bg.is_empty());
    let margin = 2 + (120usize - 96) / 2; // 14
    let expected_lead = format!("{}{bg}", " ".repeat(margin));
    let cat_rows: Vec<&String> = frame
        .iter()
        .filter(|row| {
            let plain = mehh_tui::strip_ansi(row);
            plain.contains("Quick start")
                || plain.contains("/connect") && plain.contains("Add provider")
                || plain.contains("/model") && plain.contains("Switch model")
                || plain.contains("/sessions") && plain.contains("Resume work")
                || plain.contains("/settings") && plain.contains("Preferences")
                || plain.contains("/help") && plain.contains("All commands")
        })
        .collect();
    assert_eq!(cat_rows.len(), 6, "expected 6 wide welcome card rows: {frame:#?}");
    for row in cat_rows {
        assert!(row.starts_with(&expected_lead), "leading margin must be unstyled: {row:?}");
        assert_eq!(mehh_tui::visible_width(row), 120 - margin, "right margin must stay unpainted: {row:?}");
        assert!(row.ends_with(state.theme.reset()), "row should close surface_elevated cleanly: {row:?}");
    }
    // Click regions stay aligned with their visible columns.
    let regions = state.click_regions.lock().unwrap();
    let model_region = regions
        .iter()
        .find(|r| r.action == ClickAction::OpenModelPicker)
        .expect("missing OpenModelPicker region");
    let line = mehh_tui::strip_ansi(&frame[model_region.row]);
    let clicked = mehh_tui::slice_by_column(&line, model_region.col_start, model_region.col_end);
    assert_eq!(clicked, "Test Model");
}

#[test]
fn mehhcat_header_keeps_five_cells_across_activity_and_approval() {
    let session = make_test_session();
    let editor = Editor::new();
    let mut state = make_test_state();
    state.set_theme(Theme::dark().with_color_profile(mehh_tui::ColorProfile::None));
    state.is_busy = true;
    let check = |s: &InteractiveState, expected: &str| {
        let frame = render_interactive_frame(s, &editor, &session, 80, 24);
        assert_eq!(mehh_tui::visible_width(expected), 5);
        assert!(frame[0].starts_with(&format!("{expected} mehh ")), "{}", frame[0]);
    };
    for (name, expected) in [
        ("grep", "=o_o="),
        ("edit", "=^u^="),
        ("bash", "=-_-="),
        ("call_deferred_tool", "=^u^="),
        ("custom", "=o.o="),
    ] {
        state.push_item(TranscriptItem::ToolCall {
            id: name.into(),
            name: name.into(),
            status: "running".into(),
            is_error: false,
            args_summary: "write main.rs".into(),
            output_preview: vec![],
            diff: None,
            duration_ms: None,
        });
        check(&state, expected);
    }
    state.push_item(TranscriptItem::Subagent {
        id: "a".into(),
        mode: "review".into(),
        status: "running".into(),
        is_error: false,
        children: vec![],
    });
    check(&state, "=*w*=");
    let (reply_tx, rx) = tokio::sync::oneshot::channel();
    state.pending_approval = Some(PendingApproval {
        tool_name: "edit".into(),
        args: Default::default(),
        reason: "Review".into(),
        preview: None,
        reply_tx,
    });
    check(&state, "=O_O=");
    drop(rx);
    check(&state, "=*w*=");
    state.push_item(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "Đang viết".into(),
    });
    check(&state, "=o.O=");
}

#[test]
fn mehhcat_all_eleven_faces_are_ascii_five_cells_distinct_and_themed() {
    let mut state = make_test_state();
    state.set_theme(Theme::dark());
    let mut seen = std::collections::HashSet::new();
    let check = |s: &InteractiveState, expected_face: &str, expected_color: &str| {
        let (face, color) = crate::render::mehhcat::face(s);
        assert!(face.is_ascii(), "non-ASCII face: {face:?}");
        assert_eq!(face.len(), 5, "face byte len != 5: {face:?}");
        assert_eq!(mehh_tui::visible_width(face), 5, "face width != 5: {face:?}");
        assert_eq!(face, expected_face);
        assert_eq!(color, expected_color, "wrong theme color for {face:?}");
        face
    };
    let warning = state.theme.warning.clone();
    let accent = state.theme.accent.clone();
    let error = state.theme.error.clone();
    let success = state.theme.success.clone();

    // 1. Idle
    seen.insert(check(&state, "=.w.=", &accent));
    // 2. Success (completed non-empty assistant)
    state.push_item(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "Done".into(),
    });
    seen.insert(check(&state, "=^w^=", &success));
    // 3. Error beats completed assistant
    state.last_turn_error = Some("boom".into());
    seen.insert(check(&state, "=;w;=", &error));
    // 4. Busy beats stale last_turn_error (after starting a new user turn)
    state.push_item(TranscriptItem::User("retry".into()));
    state.is_busy = true;
    seen.insert(check(&state, "=-w-=", &accent));
    // 5. Streaming/preparing assistant (non-empty text while busy)
    state.push_item(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "Streaming".into(),
    });
    seen.insert(check(&state, "=o.O=", &accent));
    // 6-10. Active tools (plus empty/unknown call_deferred_tool -> other)
    for (name, args, expected) in [
        ("read", "", "=o_o="),
        ("edit", "", "=^u^="),
        ("subagent", "", "=*w*="),
        ("bash", "", "=-_-="),
        ("call_deferred_tool", "", "=o.o="),
        ("call_deferred_tool", "unknown_tool arg", "=o.o="),
    ] {
        state.push_item(TranscriptItem::ToolCall {
            id: format!("{name}-{args}"),
            name: name.into(),
            status: "running".into(),
            is_error: false,
            args_summary: args.into(),
            output_preview: vec![],
            diff: None,
            duration_ms: None,
        });
        seen.insert(check(&state, expected, &accent));
    }
    // Active subagent item matches subagent face
    state.push_item(TranscriptItem::Subagent {
        id: "sub".into(),
        mode: "research".into(),
        status: "running".into(),
        is_error: false,
        children: vec![],
    });
    check(&state, "=*w*=", &accent);
    // 11. Approval has highest priority
    let (reply_tx, _rx) = tokio::sync::oneshot::channel();
    state.pending_approval = Some(PendingApproval {
        tool_name: "bash".into(),
        args: Default::default(),
        reason: "Review".into(),
        preview: None,
        reply_tx,
    });
    seen.insert(check(&state, "=O_O=", &warning));

    assert_eq!(seen.len(), 11, "expected 11 distinct faces, got: {seen:?}");

    // Empty/whitespace branch_label does not render dangling "git ".
    let session = make_test_session();
    let mut welcome_state = make_test_state();
    for branch in ["", "   "] {
        welcome_state.branch_label = Some(branch.into());
        let frame = render_interactive_frame(&welcome_state, &Editor::new(), &session, 88, 24);
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(!plain.contains("git "), "dangling git label for {branch:?}:\n{plain}");
    }
}
