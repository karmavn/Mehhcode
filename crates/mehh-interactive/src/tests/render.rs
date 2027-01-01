use crate::*;
use super::{make_test_session, make_test_session_in, make_test_state, temp_dir};

#[tokio::test]
async fn jobs_render_priority_and_width() {
    let _env_lock = crate::ENV_MUTEX.lock().await;
    let cwd = temp_dir("jobs_render_shell");
    let mut session = make_test_session_in(cwd.clone());
    let mut state = make_test_state();
    let _child = session.subagent_control().register(
        "中文/Việ̂t/very-long-directory-name".into(), "review".into(), Default::default(),
    );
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
        result = &mut run => panic!("shell finished before render test: {result:?}"),
        _ = async {
            loop {
                if !session.shell_jobs().active().is_empty() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        } => {}
    }
    let mut editor = Editor::new();
    editor.set_text("bản nháp");
    let draft_before = editor.text();
    jobs::open(&mut state, &session);
    {
        let items = &state.selector.as_ref().unwrap().list.items;
        assert_eq!(items.len(), 2);
        let shell_item = items.iter().find(|i| i.id.starts_with("shell/")).expect("shell row");
        let desc = shell_item.description.as_deref().unwrap_or("");
        assert!(desc.starts_with("running · shell/"), "{desc}");
        assert!(!desc.starts_with(" · "), "{desc}");
    }
    let sizes = [(40, 12), (80, 24), (100, 30), (160, 40)];
    for (width, height) in sizes {
        let frame = render_interactive_frame(&state, &editor, &session, width, height);
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(plain.contains("Jobs") && plain.contains("review") && plain.contains("shell"), "{plain}");
        assert!(frame.iter().all(|l| mehh_tui::visible_width(l) <= width), "{plain}");
    }
    let list_wide = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 100, 24).join("\n"));
    assert!(list_wide.contains("s Steer") && list_wide.contains("x Stop"), "{list_wide}");

    // Exercise View::Promote rendering for the shell/... row across narrow and wide terminals.
    let shell_key = jobs::job_rows(&state, &session).pop().expect("shell key").key;
    state.jobs.view = jobs::View::Promote(shell_key);
    jobs::refresh(&mut state, &session);
    for width in [40, 80, 100] {
        let frame = render_interactive_frame(&state, &editor, &session, width, 24);
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(plain.contains("Jobs · Promote") && plain.contains("Run in background"), "w={width}: {plain}");
        if width >= 80 {
            assert!(plain.contains("y Move to background"), "w={width}: {plain}");
        }
        assert!(frame.iter().all(|l| mehh_tui::visible_width(l) <= width), "w={width}: {plain}");
    }
    jobs::open(&mut state, &session);

    // Exercise Detail, Stop, and Steer sub-views including narrow tail visibility and secret masking.
    jobs::handle_key("enter", &session, &mut state);
    let detail_plain = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 80, 24).join("\n"));
    assert!(detail_plain.contains("Jobs · Detail") && detail_plain.contains("Enter Back"), "{detail_plain}");
    jobs::handle_key("x", &session, &mut state);
    let stop_plain = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 80, 24).join("\n"));
    assert!(stop_plain.contains("Jobs · Stop") && stop_plain.contains("y Confirm stop"), "{stop_plain}");
    jobs::handle_key("n", &session, &mut state);
    jobs::handle_key("s", &session, &mut state);
    for ch in "long steering message that overflows narrow width TAIL_OK".chars() {
        jobs::handle_key(&ch.to_string(), &session, &mut state);
    }
    for width in [40, 60, 80] {
        let frame = render_interactive_frame(&state, &editor, &session, width, 24);
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(plain.contains("Jobs · Steer") && plain.contains("TAIL_OK") && plain.contains('▏'), "w={width}: {plain}");
        assert!(plain.contains("Enter Send"), "w={width}: {plain}");
        assert!(frame.iter().all(|l| mehh_tui::visible_width(l) <= width), "w={width}: {plain}");
    }
    state.jobs.view = jobs::View::List;
    jobs::refresh(&mut state, &session);
    jobs::handle_key("s", &session, &mut state);
    for ch in "sk-ant-secret99".chars() {
        jobs::handle_key(&ch.to_string(), &session, &mut state);
    }
    let steer_masked = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 60, 24).join("\n"));
    assert!(steer_masked.contains("[sensitive input blocked]") && !steer_masked.contains("sk-ant-secret99"), "{steer_masked}");

    jobs::handle_key("escape", &session, &mut state);
    assert_eq!(editor.text(), draft_before);
    jobs::open(&mut state, &session);
    let (reply_tx, _rx) = tokio::sync::oneshot::channel();
    apply_agent_signal(
        AgentSignal::ToolApprovalRequest(Box::new(PendingApproval {
            tool_name: "bash".into(),
            args: Default::default(),
            reason: "permission".into(),
            preview: None,
            reply_tx,
        })),
        &mut session, &mut state,
    );
    jobs::open(&mut state, &session);
    assert!(state.has_tool_approval());
    for (width, height) in sizes {
        let frame = render_interactive_frame(&state, &editor, &session, width, height);
        assert!(!mehh_tui::strip_ansi(&frame.join("\n")).contains("Jobs"));
    }

    // Active ToolApproval with denial_guidance keeps tail + cursor visible at 40/60/80 cols.
    state.denial_guidance = Some("please stop and try a much safer approach END_MARK".into());
    for width in [40, 60, 80] {
        for height in [12, 24] {
            let frame = render_interactive_frame(&state, &editor, &session, width, height);
            let plain = mehh_tui::strip_ansi(&frame.join("\n"));
            assert!(plain.contains("Deny + steer") && plain.contains("END_MARK") && plain.contains('▏'), "{width}x{height}: {plain}");
            assert!(frame.iter().all(|l| mehh_tui::visible_width(l) <= width), "{width}x{height}: {plain}");
        }
    }
    state.denial_guidance = Some("sk-ant-secret99".into());
    let masked_approval = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 60, 24).join("\n"));
    assert!(masked_approval.contains("[sensitive input blocked]") && !masked_approval.contains("sk-ant-secret99"), "{masked_approval}");

    session.shell_jobs().cancel_all();
    let _ = run.await;
    drop(_cleanup);
}

#[test]
fn context_formatting_helpers() {
    assert_eq!(crate::compact_count(12_432), "12.4k");
    assert_eq!(crate::compact_count(999), "999");
    assert!(
        crate::ctx_bar(72, &mehh_tui::Theme::dark())
            .matches('█')
            .count()
            >= 5
    );
}

#[test]
fn left_right_layout_aligns_right_edge() {
    let line = crate::left_right("left", "right", 40);
    assert_eq!(mehh_tui::visible_width(&line), 40);
    assert!(line.ends_with("right"));
}

#[test]
fn compact_path_keeps_final_folder() {
    let p = std::path::Path::new("C:/Users/Admin/Projects/mehh-code");
    let s = crate::compact_path(p, 24);
    assert!(s.contains("mehh-code"), "{s}");
    assert!(s.contains("..."), "{s}");
}

#[test]
fn compact_path_counts_characters_not_bytes() {
    let p = std::path::Path::new("C:/Users/Admin/项目/меhh-код");
    for max_len in [12, 18, 24] {
        let s = crate::compact_path(p, max_len);
        assert!(s.chars().count() <= max_len, "{s} is longer than {max_len}");
    }
}

#[test]
fn elapsed_label_formats_seconds() {
    let now = std::time::Instant::now();
    let s = crate::elapsed_label(
        Some(now - std::time::Duration::from_millis(3400)),
        now,
    );
    assert!(s.contains("3.4s"), "{s}");
}

#[test]
fn user_turn_paints_every_wrapped_line_full_width() {
    let text = "alpha beta gamma delta epsilon zeta eta theta iota kappa";
    let lines = crate::render_user_turn(text, 20, &mehh_tui::Theme::dark());
    assert!(lines.len() > 1, "must wrap: {lines:?}");
    assert!(
        lines
            .iter()
            .all(|l| mehh_tui::visible_width(l) == 20),
        "{lines:?}"
    );
    assert!(lines
        .iter()
        .all(|l| l.contains("\x1b[48;2;35;38;46m")));
}

#[test]
fn status_icon_uses_monospace_glyphs() {
    let t = mehh_tui::Theme::dark();
    assert!(crate::status_icon("running", false, 0, &t).contains('⠋'));
    assert!(crate::status_icon("completed", false, 0, &t).contains('✓'));
    assert!(crate::status_icon("failed", true, 0, &t).contains('✗'));
    assert!(crate::status_icon("blocked", false, 0, &t).contains('◌'));
}

#[test]
fn minor_fixes_scroll_pill_label_and_hidden_when_fits() {
    let pill = crate::scroll_pill_text(5, 10, 2);
    assert!(
        pill.contains("Ctrl+End to jump"),
        "scroll pill must say Ctrl+End to jump: {pill}"
    );

    let session = make_test_session();
    let mut state = make_test_state();
    state.push_item(TranscriptItem::System("short".to_string()));
    state.scroll_offset = 3;
    let frame = render_interactive_frame(&state, &Editor::new(), &session, 80, 24);
    let plain = mehh_tui::strip_ansi(&frame.join("\n"));
    assert!(
        !plain.contains("Paused at"),
        "scroll pill must stay hidden when max_scroll == 0: {plain}"
    );
}

#[tokio::test]
async fn minor_fixes_tree_summarize_without_id_and_name_uses_active_branch() {
    let mut session = make_test_session();
    let mut state = make_test_state();

    handle_slash_command("/tree --summarize", &mut session, &mut state, None).await;
    assert!(
        state.items.iter().any(|it| matches!(it, TranscriptItem::System(s) if s.contains("Usage: /tree"))),
        "missing usage message for /tree --summarize without entry id"
    );

    // /name with no argument after setting an empty name should report no name set
    session.session_mut().set_session_name(Some("alpha")).unwrap();
    session.session_mut().set_session_name(Some("   ")).unwrap();
    handle_slash_command("/name", &mut session, &mut state, None).await;
    assert!(
        matches!(state.items.last(), Some(TranscriptItem::System(s)) if s.contains("no name")),
        "cleared/blank session name must report no name set: {:?}",
        state.items.last()
    );
}

#[tokio::test]
async fn minor_fix_start_turn_image_only_has_no_empty_text_block() {
    let session = make_test_session();
    let mut state = make_test_state();
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let img = mehh_ai::UserContentBlock::Image(mehh_ai::ImageContent {
        data: "AAAA".to_string(),
        mime_type: "image/png".to_string(),
    });
    start_turn(&session, &mut state, "", vec![img], &agent_tx);
    while let Some(sig) = agent_rx.recv().await {
        if let AgentSignal::Finished(_, messages) = sig {
            let Some(Message::User(u)) = messages.first() else {
                panic!("expected UserMessage");
            };
            let UserContent::Blocks(blocks) = &u.content else {
                panic!("expected Blocks");
            };
            assert!(
                !blocks
                    .iter()
                    .any(|b| matches!(b, UserContentBlock::Text(t) if t.text.is_empty())),
                "must not insert empty Text(\"\") block on image-only prompt: {blocks:?}"
            );
            assert_eq!(blocks.len(), 1);
            break;
        }
    }
}

#[test]
fn render_markdown_incremental_handles_stale_non_char_boundary_prefix() {
    let dark = Theme::load(Some("dark"));
    let old_doc = format!("{}\n\n{}", "a ".repeat(80), "b ".repeat(80));
    let (_, prev) = crate::render::render_markdown_incremental(&old_doc, &dark, 72, None, 1);
    let stale = prev.expect("expected prefix cache entry");
    assert!(stale.prefix_byte_len >= 158);

    // Place a 3-byte UTF-8 character across `stale.prefix_byte_len` with `split_byte > stale.prefix_byte_len`.
    let pad_len = stale.prefix_byte_len - 1;
    let new_doc = format!(
        "{}ế remaining first paragraph words.\n\n{}",
        "x".repeat(pad_len),
        "c ".repeat(80)
    );
    assert!(!new_doc.is_char_boundary(stale.prefix_byte_len));
    let split = crate::render::find_safe_markdown_split(&new_doc).expect("split for new_doc");
    assert!(stale.prefix_byte_len < split);

    let (lines, _) =
        crate::render::render_markdown_incremental(&new_doc, &dark, 72, Some(&stale), 1);
    assert_eq!(lines, mehh_tui::render_markdown(&new_doc, &dark, 72));
}

#[test]
fn find_safe_markdown_split_handles_multibyte_utf8_at_html_tag_offsets() {
    let dark = Theme::load(Some("dark"));

    // 1. Exact crash reproduction: 'à' occupies bytes 5..7, straddling open.len() == 6 ("<style").
    let vn_line = "Có là một đoạn văn bản tiếng Việt.";
    assert!(!vn_line.is_char_boundary(6));
    let vn_doc = format!("{vn_line}\n\n{}\n\nTrailing paragraph.", "Body text. ".repeat(25));
    assert!(
        crate::render::find_safe_markdown_split_with_html(&vn_doc).is_some(),
        "Vietnamese prose must split cleanly without panicking"
    );
    let (rendered, _) = crate::render::render_markdown_incremental(&vn_doc, &dark, 72, None, 1);
    assert_eq!(rendered, mehh_tui::render_markdown(&vn_doc, &dark, 72));

    // 2. Multi-byte UTF-8 straddling all 4 raw HTML tag lengths (4, 6, 7, 9), including `<...` lines.
    for (bad_offset, line) in [
        (4usize, "aa à prose straddling offset 4"),
        (6usize, "Có là prose straddling offset 6"),
        (7usize, "aaaaa à prose straddling offset 7"),
        (9usize, "aaaaaaa à prose straddling offset 9"),
        (4usize, "<a à"),
        (6usize, "<a b à"),
        (7usize, "<abcd à"),
        (9usize, "<abcdef à"),
    ] {
        assert!(
            !line.is_char_boundary(bad_offset),
            "test line {line:?} must straddle byte offset {bad_offset}"
        );
        let doc = format!("{line}\n\n{}\n\nTrailing paragraph.", "Word ".repeat(60));
        assert!(
            crate::render::find_safe_markdown_split_with_html(&doc).is_some(),
            "line {line:?} must split cleanly"
        );
    }

    // "<styleà>" matches ASCII prefix "<style" but is followed by multi-byte UTF-8, not '>' or whitespace.
    let style_utf8_doc = format!("<styleà>\n\n{}\n\nTrailing paragraph.", "Word ".repeat(60));
    let (_, ends_html) = crate::render::find_safe_markdown_split_with_html(&style_utf8_doc)
        .expect("<styleà> doc must split");
    assert!(
        !ends_html,
        "<styleà> must not be treated as a raw <style> HTML block"
    );

    // 3. Positive raw HTML block guard: blank lines inside raw blocks must not split,
    //    and a blank line after the closing tag splits with ends_with_html_block == true.
    for (open, close) in [
        ("<pre>", "</pre>"),
        ("<SCRIPT type=\"text/javascript\">", "</script>"),
        ("<STYLE>", "</style>"),
        ("<textarea>", "</textarea>"),
    ] {
        let open_only_doc = format!(
            "{open}\n{}\n\n{}",
            "inside raw html block line\n".repeat(15),
            "still inside unclosed raw html block"
        );
        assert_eq!(
            crate::render::find_safe_markdown_split_with_html(&open_only_doc),
            None,
            "unclosed {open} block must suppress splitting across blank lines"
        );

        let closed_doc = format!(
            "{open}\n{}\n\n{close}\n\nTrailing paragraph after html.",
            "inside raw html block line\n".repeat(15)
        );
        let (_, ends_html) = crate::render::find_safe_markdown_split_with_html(&closed_doc)
            .unwrap_or_else(|| panic!("closed {open}..{close} block should split after blank line"));
        assert!(
            ends_html,
            "split right after closed {open}..{close} block should mark ends_with_html_block"
        );
    }
}

#[test]
fn scrollbar_resets_sgr_before_padding_on_wrapped_inline_code() {
    let dir = temp_dir("scrollbar_bg_bleed");
    let session = make_test_session_in(dir.clone());
    let mut state = make_test_state();
    // Exercise SGR resets even when the test runner exports NO_COLOR.
    state.set_theme(Theme::dark());
    let editor = Editor::new().with_prefix("> ");

    for i in 0..20 {
        state.push_item(TranscriptItem::System(format!("filler {i}")));
    }
    state.push_item(TranscriptItem::Assistant {
        thinking: String::new(),
        text: "- PS error: `The token '&&' is not a valid statement separator.`".to_string(),
    });

    let frame = render_interactive_frame(&state, &editor, &session, 60, 14);
    let row = frame
        .iter()
        .find(|l| {
            let plain = mehh_tui::strip_ansi(l);
            plain.contains("statement") && !plain.contains("separator")
        })
        .unwrap_or_else(|| {
            let plain_frame: Vec<String> = frame.iter().map(|l| mehh_tui::strip_ansi(l)).collect();
            panic!("expected wrapped inline code row containing 'statement':\n{}", plain_frame.join("\n"));
        });

    let stmt_end = row.find("statement").expect("statement in row") + "statement".len();
    let tail = &row[stmt_end..];
    let sb_pos = tail
        .find('│')
        .or_else(|| tail.find('┃'))
        .unwrap_or_else(|| panic!("expected scrollbar marker in row tail: {tail:?}"));
    let before_sb = &tail[..sb_pos];
    let reset_pos = before_sb
        .find("\x1b[49m")
        .or_else(|| before_sb.find("\x1b[0m"))
        .unwrap_or_else(|| panic!("missing background/SGR reset before scrollbar: {tail:?}"));
    assert!(
        !before_sb[..reset_pos].contains(' '),
        "padding spaces appeared before background reset in {tail:?}"
    );
    assert!(
        before_sb.contains("\x1b[0m"),
        "scrollbar fast path must reset SGR before padding and scrollbar marker: {tail:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn incremental_streaming_markdown_handles_shortened_or_mutated_prefix_safely() {
    let dark = Theme::load(Some("dark"));
    let long_doc = format!(
        "# Heading\n\n{}\n\n{}\n\n{}\n",
        "First paragraph content with words. ".repeat(8),
        "Second paragraph content with words. ".repeat(8),
        "Third paragraph trailing words. ".repeat(4)
    );
    assert!(long_doc.len() >= 600);

    let (initial_lines, prev_cache) =
        crate::render::render_markdown_incremental_streaming(&long_doc, &dark, 72, None, 1);
    assert_eq!(initial_lines, mehh_tui::render_markdown(&long_doc, &dark, 72));
    let prev = prev_cache.expect("600+ B doc must populate prefix cache");
    assert!(prev.prefix_byte_len > 200);

    // 1. Shortened 400 B string reusing previous StreamingMarkdownPrefix (both untrusted and streaming).
    let mut cut = 400.min(long_doc.len());
    while cut > 0 && !long_doc.is_char_boundary(cut) {
        cut -= 1;
    }
    let shorter = &long_doc[..cut];
    let (short_untrusted, _) =
        crate::render::render_markdown_incremental(shorter, &dark, 72, Some(&prev), 1);
    assert_eq!(short_untrusted, mehh_tui::render_markdown(shorter, &dark, 72));
    let (short_streaming, _) =
        crate::render::render_markdown_incremental_streaming(shorter, &dark, 72, Some(&prev), 1);
    assert_eq!(short_streaming, mehh_tui::render_markdown(shorter, &dark, 72));

    // 2. Shorter 120 B string (below split threshold).
    let tiny = &long_doc[..120];
    let (tiny_lines, tiny_cache) =
        crate::render::render_markdown_incremental_streaming(tiny, &dark, 72, Some(&prev), 1);
    assert!(tiny_cache.is_none());
    assert_eq!(tiny_lines, mehh_tui::render_markdown(tiny, &dark, 72));

    // 3. Mutated early prefix of >= 600 B reusing previous StreamingMarkdownPrefix.
    let mutated = format!("MUTATED PREFIX! {}", &long_doc[16..]);
    let (mut_lines, _) =
        crate::render::render_markdown_incremental(&mutated, &dark, 72, Some(&prev), 1);
    assert_eq!(mut_lines, mehh_tui::render_markdown(&mutated, &dark, 72));

    // 4. Non-char-boundary stale prefix_byte_len on streaming helper must not panic.
    let mut non_boundary = format!(
        "{}ế boundary test\n\n{}",
        "a".repeat(prev.prefix_byte_len.saturating_sub(1)),
        "Tail words here. ".repeat(20)
    );
    while non_boundary.len() <= prev.prefix_byte_len {
        non_boundary.push_str(" extra");
    }
    assert!(!non_boundary.is_char_boundary(prev.prefix_byte_len));
    let (utf8_lines, _) = crate::render::render_markdown_incremental_streaming(
        &non_boundary,
        &dark,
        72,
        Some(&prev),
        1,
    );
    assert_eq!(utf8_lines, mehh_tui::render_markdown(&non_boundary, &dark, 72));
}

#[test]
fn incremental_streaming_markdown_advances_boundary_across_code_fence_and_html_block() {
    let dark = Theme::load(Some("dark"));
    let doc = concat!(
        "Introductory paragraph with plenty of words so the first safe boundary activates before the fenced block.\n\n",
        "Second introductory paragraph pushing the byte length well beyond two hundred fifty six bytes cleanly.\n\n",
        "```rust\n",
        "fn demo() {\n\n",
        "    // [not_a_ref]: https://ignored.example.com\n",
        "    println!(\"inside code fence\");\n",
        "}\n",
        "```\n\n",
        "Post-fence paragraph before a raw HTML block.\n\n",
        "<pre>\n",
        "raw html line one\n\n",
        "raw html line two\n",
        "</pre>\n\n",
        "Paragraph between raw HTML and CommonMark HTML block.\n\n",
        "<div>\n",
        "commonmark html block line\n",
        "</div>\n\n",
        "Trailing paragraph one after HTML block.\n\n",
        "Final trailing paragraph at the end of the stream.\n"
    );
    assert!(doc.len() > 512);

    let mut cache: Option<crate::state::StreamingMarkdownPrefix> = None;
    let mut max_prefix_byte_len = 0usize;
    let mut saw_html_true = false;
    let mut saw_html_false_after_true = false;

    let mut step = 19usize;
    while step <= doc.len() {
        while step < doc.len() && !doc.is_char_boundary(step) {
            step += 1;
        }
        let partial = &doc[..step];
        let (inc_lines, next_cache) = crate::render::render_markdown_incremental_streaming(
            partial,
            &dark,
            72,
            cache.as_ref(),
            1,
        );
        let full_lines = mehh_tui::render_markdown(partial, &dark, 72);
        assert_eq!(
            inc_lines, full_lines,
            "streaming mismatch at byte {step}:\npartial={partial:?}"
        );
        if let Some(ref c) = next_cache {
            assert!(
                c.prefix_byte_len >= max_prefix_byte_len,
                "prefix_byte_len regressed from {max_prefix_byte_len} to {} at step {step}",
                c.prefix_byte_len
            );
            max_prefix_byte_len = c.prefix_byte_len;
            if c.ends_with_html_block {
                saw_html_true = true;
            } else if saw_html_true {
                saw_html_false_after_true = true;
            }
        }
        cache = next_cache;
        if step == doc.len() {
            break;
        }
        step = (step + 23).min(doc.len());
    }

    assert!(max_prefix_byte_len > 300);
    assert!(saw_html_true, "must cross HTML block boundary");
    assert!(
        saw_html_false_after_true,
        "must advance past HTML block into trailing paragraphs"
    );
}

#[test]
fn incremental_streaming_markdown_hasher_matches_oneshot_across_arbitrary_splits() {
    let payload = b"0123456789abcdef-Vietnamese:\xE1\xBA\xBF-\n\n```rust\nfn f() {}\n```\n";
    let mut oneshot = crate::render::IncrementalHasher128::new();
    oneshot.absorb(payload);
    let expected = oneshot.finish();

    for chunk_size in [1usize, 2, 3, 5, 7, 8, 9, 13, 17, 32] {
        let mut inc = crate::render::IncrementalHasher128::new();
        for chunk in payload.chunks(chunk_size) {
            inc.absorb(chunk);
        }
        assert_eq!(
            inc.finish(),
            expected,
            "chunk size {chunk_size} hash diverged from one-shot"
        );
    }
}

#[test]
fn find_safe_markdown_split_from_returns_absolute_offsets_for_short_tails() {
    use crate::render::SplitScanResult;

    let short = "Alpha.\n\nBeta.\n\nGamma.";
    assert!(short.len() < 256);
    assert_eq!(
        crate::render::find_safe_markdown_split_from(short, 0),
        SplitScanResult::Clean(None),
        "start_byte == 0 must keep < 256 bailout"
    );

    let p1 = "First paragraph with enough padding words to exceed two hundred fifty six bytes easily. ".repeat(4);
    let doc_prefix = format!("{p1}\n\nSecond short.");
    let first_split = match crate::render::find_safe_markdown_split_from(&doc_prefix, 0) {
        SplitScanResult::Clean(Some((idx, _))) => idx,
        other => panic!("expected first split, got {other:?}"),
    };
    let doc = format!("{doc_prefix}\n\nThird short.");
    assert!(doc[first_split..].len() < 256);
    let second_split = match crate::render::find_safe_markdown_split_from(&doc, first_split) {
        SplitScanResult::Clean(Some((idx, _))) => idx,
        other => panic!("expected second split in short tail, got {other:?}"),
    };
    assert!(
        second_split > first_split,
        "split offset {second_split} must be absolute and > {first_split}"
    );
    assert_eq!(
        crate::render::find_safe_markdown_split_from(&doc, 0),
        SplitScanResult::Clean(Some((second_split, false)))
    );

    let with_short_ref = format!("{doc_prefix}\n\n[id]: https://example.com\n");
    assert!(with_short_ref[first_split..].len() < 256);
    assert_eq!(
        crate::render::find_safe_markdown_split_from(&with_short_ref, first_split),
        SplitScanResult::SawRefLinkDef
    );
}

#[test]
fn incremental_streaming_markdown_live_stream_never_freezes_on_none_hash_and_thinking_toggle() {
    let dir = crate::TempTestDir::new("live_stream_none_hash");
    let session = make_test_session_in(dir.path().to_path_buf());
    let mut state = make_test_state();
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
            assistant_message_event: AssistantMessageEvent::ThinkingDelta {
                content_index: 0,
                delta: "reasoning step one\nreasoning step two".to_string(),
                partial: dummy_ast_msg.clone(),
            },
        },
    );

    let chunks = [
        (
            "CHUNK_ONE_MARKER_GAMMA",
            format!("CHUNK_ONE_MARKER_GAMMA {}\n\n", "Streamed paragraph one. ".repeat(14)),
        ),
        ("CHUNK_TWO_MARKER_ALPHA", "CHUNK_TWO_MARKER_ALPHA\n\n".to_string()),
        ("CHUNK_THREE_MARKER_BETA", "CHUNK_THREE_MARKER_BETA".to_string()),
    ];
    let mut prev_frame: Option<Vec<String>> = None;
    for (marker, chunk) in &chunks {
        apply_agent_event(
            &mut state,
            &AgentEvent::MessageUpdate {
                message: dummy_ast_msg.clone(),
                assistant_message_event: AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: chunk.clone(),
                    partial: dummy_ast_msg.clone(),
                },
            },
        );
        let frame = render_interactive_frame(&state, &editor, &session, 80, 40);
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(plain.contains(marker), "frame missing marker {marker:?}:\n{plain}");
        if let Some(prev) = prev_frame.take() {
            assert_ne!(frame, prev, "live stream frame must not freeze when text_hash is None");
        }
        prev_frame = Some(frame);
        let cache = state.transcript_cache.lock().unwrap();
        assert!(
            cache[0].as_ref().unwrap().text_hash.is_none(),
            "busy streaming item must skip full text hashing"
        );
    }

    // Toggling thinking_expanded mid-stream preserves text without freezing or dropping content.
    state.thinking_expanded = true;
    let expanded_frame = render_interactive_frame(&state, &editor, &session, 80, 40);
    let expanded_plain = mehh_tui::strip_ansi(&expanded_frame.join("\n"));
    assert!(expanded_plain.contains("reasoning step two"));
    assert!(expanded_plain.contains("CHUNK_THREE_MARKER_BETA"));

    // Turning off busy populates text_hash & item_hash cleanly.
    apply_agent_event(&mut state, &AgentEvent::AgentEnd { messages: Vec::new() });
    let _ = render_interactive_frame(&state, &editor, &session, 80, 24);
    let cache = state.transcript_cache.lock().unwrap();
    let entry = cache[0].as_ref().unwrap();
    assert!(entry.text_hash.is_some());
    assert!(entry.item_hash.is_some());
}

#[tokio::test]
async fn mehh_studio_side_rail_visibility_toggle_and_click_offsets() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let editor = Editor::new().with_prefix(" ❯ ");

    // Welcome screen keeps rail hidden even at 120 cols.
    let welcome = render_interactive_frame(&state, &editor, &session, 120, 24);
    assert!(!mehh_tui::strip_ansi(&welcome.join("\n")).contains("SESSION"));

    // Active transcript enables rail at >= 120 cols and hides it at 119 cols.
    state.branch_label = Some("main".into());
    state.turn_edits = (4, 1);
    state.push_item(TranscriptItem::User("check rail".into()));
    state.push_item(TranscriptItem::ToolCall {
        id: "e1".into(),
        name: "edit".into(),
        status: "completed".into(),
        is_error: false,
        args_summary: "crates/mehh-interactive/src/render.rs".into(),
        output_preview: vec![],
        diff: Some("@@ -10,2 +10,2 @@\n-let old = 1;\n+let new = 2;".into()),
        duration_ms: Some(12),
    });

    let frame_119 = render_interactive_frame(&state, &editor, &session, 119, 24);
    let plain_119 = mehh_tui::strip_ansi(&frame_119.join("\n"));
    assert!(!plain_119.contains("ACTIVITY"), "rail must stay hidden at 119 cols");
    assert!(frame_119.iter().all(|l| mehh_tui::visible_width(l) <= 119));

    let frame_120 = render_interactive_frame(&state, &editor, &session, 120, 24);
    assert_eq!(frame_120.len(), 24);
    assert!(frame_120.iter().all(|l| mehh_tui::visible_width(l) <= 120));
    let plain_120 = mehh_tui::strip_ansi(&frame_120.join("\n"));
    for label in ["SESSION", "CONTEXT", "ACTIVITY", "CHANGED", "render.rs", "Alt+L rail"] {
        assert!(plain_120.contains(label), "missing rail label {label:?}:\n{plain_120}");
    }
    // Dual-gutter diff (`old new │`) and inline highlight background with row tint restored.
    assert!(plain_120.contains(" 10     │ -let old = 1;"), "{plain_120}");
    assert!(plain_120.contains("     10 │ +let new = 2;"), "{plain_120}");
    let joined_raw = frame_120.join("\n");
    assert!(joined_raw.contains(&state.theme.diff_add_hi_bg));
    assert!(joined_raw.contains(&state.theme.diff_del_hi_bg));

    // Rail click regions sit strictly inside the right 28 columns (col >= left_w + 1 == 92).
    let open_jobs_region = state
        .click_regions
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.action == ClickAction::OpenJobs && r.col_start >= 92)
        .cloned()
        .expect("expected OpenJobs click region inside side rail");
    assert!(open_jobs_region.col_end <= 120);

    // /rail and /sidebar toggle cleanly and hide the rail at 120 cols.
    assert_eq!(
        handle_slash_command("/rail", &mut session, &mut state, None).await,
        SlashCommandOutcome::Handled
    );
    assert!(!state.side_rail_visible);
    let hidden = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 120, 24).join("\n"));
    assert!(!hidden.contains("ACTIVITY"));
    assert_eq!(
        handle_slash_command("/sidebar", &mut session, &mut state, None).await,
        SlashCommandOutcome::Handled
    );
    assert!(state.side_rail_visible);
    assert!(state.keybindings.matches("alt+l", mehh_tui::TuiAction::ToggleSideRail));

    // Opening a modal hides the rail even at 120 cols.
    crate::jobs::open(&mut state, &session);
    let modal_plain = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 120, 24).join("\n"));
    assert!(!modal_plain.contains("CHANGED  +4"), "rail must hide behind modal:\n{modal_plain}");
}

#[test]
fn mehh_studio_priority_footer_and_elevated_composer_cursor_and_bg() {
    let session = make_test_session();
    let mut state = make_test_state();
    state.push_item(TranscriptItem::User("hello".into()));
    let mut editor = Editor::new()
        .with_prefix(" ❯ ")
        .with_placeholder("Ask Mehhcode…");

    // Priority-collapse footer across narrow and wide widths never overflows and keeps /help.
    for width in [40usize, 52, 60, 80, 100, 119, 120, 160] {
        let frame = render_interactive_frame(&state, &editor, &session, width, 24);
        assert_eq!(frame.len(), 24);
        assert!(
            frame.iter().all(|l| mehh_tui::visible_width(l) <= width),
            "overflow at width={width}"
        );
        let footer = mehh_tui::strip_ansi(&frame[23]);
        assert!(footer.contains("ctx ") && footer.contains('%'), "w={width}: {footer}");
        if width >= 52 {
            assert!(footer.contains("/help"), "w={width}: {footer}");
        }
    }

    // Elevated composer keeps surface_elevated active after placeholder reset and never duplicates `❯`.
    state.set_theme(mehh_tui::Theme::dark());
    let frame_120 = render_interactive_frame(&state, &editor, &session, 120, 24);
    let composer_row = frame_120
        .iter()
        .find(|l| mehh_tui::strip_ansi(l).contains("Ask Mehhcode"))
        .expect("composer row missing");
    let composer_plain = mehh_tui::strip_ansi(composer_row);
    assert_eq!(composer_plain.matches('❯').count(), 1, "duplicate prompt prefix: {composer_plain:?}");
    let bg = state.theme.surface_elevated.as_str();
    assert!(
        composer_row.contains(&format!("\x1b[0m{bg}")),
        "surface_elevated dropped after reset in composer: {composer_row:?}"
    );
    // On Ansi16, surface_bg stays transparent so dark surfaces do not collapse to solid black.
    state.set_theme(mehh_tui::Theme::dark().with_color_profile(mehh_tui::ColorProfile::Ansi16));
    let frame_ansi16 = render_interactive_frame(&state, &editor, &session, 120, 24);
    let composer_ansi16 = frame_ansi16
        .iter()
        .find(|l| mehh_tui::strip_ansi(l).contains("Ask Mehhcode"))
        .expect("composer row missing on Ansi16");
    assert!(
        !composer_ansi16.contains("\x1b[40m"),
        "Ansi16 composer should not paint solid black surface_elevated: {composer_ansi16:?}"
    );

    // Long draft with cursor at exact EOL of left_w (91) must keep CURSOR_MARKER inside [0, 91).
    editor.set_text(&"x".repeat(88));
    let raw = format!(" ❯ {}{}", "x".repeat(88), mehh_tui::CURSOR_MARKER);
    let clamped = mehh_tui::clamp_eol_cursor_marker(&raw, 91);
    let pos = clamped.find(mehh_tui::CURSOR_MARKER).expect("cursor marker lost");
    assert!(
        mehh_tui::visible_width(&clamped[pos + mehh_tui::CURSOR_MARKER.len()..]) > 0,
        "cursor marker remained at EOL and would invert rail separator"
    );

    // NO_COLOR emits zero SGR even with Side Rail visible at 120 cols.
    state.set_theme(mehh_tui::Theme::dark().with_color_profile(mehh_tui::ColorProfile::None));
    let plain_frame = render_interactive_frame(&state, &editor, &session, 120, 24);
    for line in &plain_frame {
        assert!(!line.contains("\x1b["), "NO_COLOR frame leaked SGR: {line:?}");
    }
}

#[test]
fn rail_tight_heights_120x6_120x12_activity_cap_and_ansi16_blank_width() {
    let session = make_test_session();
    let mut state = make_test_state();
    state.rail_pinned = true;
    state.push_item(TranscriptItem::User("tight rail".into()));
    let editor = Editor::new().with_prefix(" ❯ ");

    // 120x6: header=1, footer=1, content_height=4 -> only SESSION fits.
    let frame_6 = render_interactive_frame(&state, &editor, &session, 120, 6);
    assert_eq!(frame_6.len(), 6);
    assert!(frame_6.iter().all(|l| mehh_tui::visible_width(l) <= 120));
    let plain_6 = mehh_tui::strip_ansi(&frame_6.join("\n"));
    assert!(plain_6.contains("SESSION"), "{plain_6}");
    assert!(!plain_6.contains("CONTEXT"), "{plain_6}");
    assert!(!plain_6.contains("ACTIVITY"), "{plain_6}");
    assert!(!plain_6.contains("CHANGED"), "{plain_6}");

    // 120x12: header=2, footer=1, content_height=9 -> SESSION + CONTEXT fit; ACTIVITY/CHANGED omitted.
    let frame_12 = render_interactive_frame(&state, &editor, &session, 120, 12);
    assert_eq!(frame_12.len(), 12);
    assert!(frame_12.iter().all(|l| mehh_tui::visible_width(l) <= 120));
    let plain_12 = mehh_tui::strip_ansi(&frame_12.join("\n"));
    assert!(plain_12.contains("SESSION"), "{plain_12}");
    assert!(plain_12.contains("CONTEXT"), "{plain_12}");
    assert!(!plain_12.contains("ACTIVITY"), "{plain_12}");
    assert!(!plain_12.contains("CHANGED"), "{plain_12}");

    // ACTIVITY partial capping when 2 or 3 rows remain after SESSION + CONTEXT.
    let _job1 = session.subagent_control().register("j1".into(), "coding".into(), Default::default());
    let _job2 = session.subagent_control().register("j2".into(), "review".into(), Default::default());
    let metrics = crate::render::compute_context_metrics(&state, &session);
    let extra = usize::from(crate::render::sandbox_badge(&session, &state.theme).is_some());

    let rail_0_left = crate::render::render_side_rail(&state, &session, 8 + extra, &metrics);
    let plain_0_left = mehh_tui::strip_ansi(&rail_0_left.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n"));
    assert!(!plain_0_left.contains("ACTIVITY"), "{plain_0_left}");

    let rail_2_left = crate::render::render_side_rail(&state, &session, 10 + extra, &metrics);
    assert_eq!(rail_2_left.len(), 10 + extra);
    let tail_2: Vec<String> = rail_2_left.iter().skip(8 + extra).map(|r| mehh_tui::strip_ansi(&r.text)).collect();
    assert!(tail_2[0].contains("ACTIVITY"), "expected header without divider: {tail_2:?}");
    assert!(tail_2[1].contains('j') || tail_2[1].contains("coding") || tail_2[1].contains("review"), "expected 1 activity row: {tail_2:?}");

    let rail_3_left = crate::render::render_side_rail(&state, &session, 11 + extra, &metrics);
    assert_eq!(rail_3_left.len(), 11 + extra);
    let tail_3: Vec<String> = rail_3_left.iter().skip(8 + extra).map(|r| mehh_tui::strip_ansi(&r.text)).collect();
    assert!(tail_3[0].contains('─'), "expected divider when 3 rows left: {tail_3:?}");
    assert!(tail_3[1].contains("ACTIVITY"), "{tail_3:?}");
    assert!(tail_3[2].contains('j') || tail_3[2].contains("coding") || tail_3[2].contains("review"), "{tail_3:?}");

    // Ansi16 blank rows must still be RAIL_WIDTH spaces, never "" and never SGR 40.
    state.set_theme(mehh_tui::Theme::dark().with_color_profile(mehh_tui::ColorProfile::Ansi16));
    let rail_ansi16 = crate::render::render_side_rail(&state, &session, 26, &metrics);
    assert_eq!(rail_ansi16.len(), 26);
    for row in &rail_ansi16 {
        assert_eq!(mehh_tui::visible_width(&row.text), crate::render::RAIL_WIDTH, "row={:?}", row.text);
        assert!(!row.text.contains("\x1b[40m"), "row={:?}", row.text);
    }
}

#[test]
fn paint_surface_row_truncates_preserves_cursor_and_patches_sgr_resets() {
    let bg = "\x1b[48;2;30;32;40m";
    let reset = "\x1b[0m";

    // Over-width truncation preserves visible width and CURSOR_MARKER inside [0, width).
    let long = format!("{}x", "a".repeat(20));
    let trunc = crate::render::paint_surface_row(&long, 10, bg, reset);
    assert_eq!(mehh_tui::visible_width(&trunc), 10);
    let with_cursor = format!("{}{}", "b".repeat(12), mehh_tui::CURSOR_MARKER);
    let cur_row = crate::render::paint_surface_row(&with_cursor, 8, bg, reset);
    assert_eq!(mehh_tui::visible_width(&cur_row), 8);
    let pos = cur_row.find(mehh_tui::CURSOR_MARKER).expect("cursor marker lost");
    assert!(mehh_tui::visible_width(&cur_row[pos + mehh_tui::CURSOR_MARKER.len()..]) > 0);

    // Patches \x1b[m, \x1b[0;31m, \x1b[49m, \x1b[31;49m without redundant bg before pad spaces.
    for seq in ["\x1b[m", "\x1b[0;31m", "\x1b[49m", "\x1b[31;49m"] {
        let input = format!("hi{seq}");
        let painted = crate::render::paint_surface_row(&input, 6, bg, reset);
        assert!(painted.contains(&format!("{seq}{bg}")), "missing bg restore for {seq:?}: {painted:?}");
        assert_eq!(painted.matches(bg).count(), 2, "redundant bg for {seq:?}: {painted:?}");
        assert_eq!(mehh_tui::visible_width(&painted), 6);
    }

    // Preserves inner bg and ignores 0/49 inside 38;2;r;g;b foreground colors.
    let inner_bg = "\x1b[48;2;1;2;3m";
    let painted_inner = crate::render::paint_surface_row(&format!("{inner_bg}hi"), 6, bg, reset);
    assert!(painted_inner.contains(&format!("{inner_bg}hi{bg}    {reset}")), "{painted_inner:?}");
    let fg_with_49 = "\x1b[38;2;255;0;49mhi";
    let painted_fg = crate::render::paint_surface_row(fg_with_49, 6, bg, reset);
    assert_eq!(painted_fg.matches(bg).count(), 1, "false bg restore on 38;2;255;0;49m: {painted_fg:?}");

    // Colon SGR subparams for inner bg and fg colors containing 49.
    let colon_inner = "hi\x1b[0;48:2::1:2:3mxy";
    let painted_colon_inner = crate::render::paint_surface_row(colon_inner, 6, bg, reset);
    assert_eq!(
        painted_colon_inner,
        format!("{bg}hi\x1b[0;48:2::1:2:3mxy{bg}  {reset}"),
        "{painted_colon_inner:?}"
    );
    let colon_cleared = "hi\x1b[48:2::1:2:3;49mxy";
    let painted_colon_cleared = crate::render::paint_surface_row(colon_cleared, 6, bg, reset);
    assert_eq!(
        painted_colon_cleared,
        format!("{bg}hi\x1b[48:2::1:2:3;49m{bg}xy  {reset}"),
        "{painted_colon_cleared:?}"
    );
    let colon_fg_49 = "hi\x1b[38:2::255:0:49mxy";
    let painted_colon_fg = crate::render::paint_surface_row(colon_fg_49, 6, bg, reset);
    assert_eq!(painted_colon_fg.matches(bg).count(), 1, "{painted_colon_fg:?}");

    // pad == 0 with trailing reset avoids redundant {bg} immediately before {reset}.
    let trailing_reset = crate::render::paint_surface_row("hi\x1b[0m", 2, bg, reset);
    assert_eq!(trailing_reset, format!("{bg}hi\x1b[0m{reset}"), "{trailing_reset:?}");

    // raw_w == width with EOL CURSOR_MARKER pulls marker strictly inside [0, width) for both bg and no-bg.
    let eol_cursor = format!("{}{}", "c".repeat(8), mehh_tui::CURSOR_MARKER);
    let eol_painted = crate::render::paint_surface_row(&eol_cursor, 8, bg, reset);
    assert_eq!(mehh_tui::visible_width(&eol_painted), 8);
    let eol_pos = eol_painted.find(mehh_tui::CURSOR_MARKER).expect("cursor marker lost");
    assert!(mehh_tui::visible_width(&eol_painted[eol_pos + mehh_tui::CURSOR_MARKER.len()..]) > 0);
    let eol_nobg = crate::render::paint_surface_row(&eol_cursor, 8, "", reset);
    assert!(!eol_nobg.contains("\x1b[48;"));
    assert_eq!(mehh_tui::visible_width(&eol_nobg), 8);
    let nobg_pos = eol_nobg.find(mehh_tui::CURSOR_MARKER).expect("cursor marker lost on no-bg");
    assert!(mehh_tui::visible_width(&eol_nobg[nobg_pos + mehh_tui::CURSOR_MARKER.len()..]) > 0);
}

#[test]
fn collect_changed_files_normalizes_summaries_and_accumulates_edits() {
    let mut state = make_test_state();
    let push_tc = |s: &mut InteractiveState, id: &str, name: &str, args: &str, diff: &str| {
        s.push_item(TranscriptItem::ToolCall {
            id: id.into(),
            name: name.into(),
            status: "completed".into(),
            is_error: false,
            args_summary: args.into(),
            output_preview: vec![],
            diff: Some(diff.into()),
            duration_ms: Some(1),
        });
    };

    // Oldest edit to a.rs should still sum even with > 5 distinct files added after it.
    push_tc(&mut state, "1", "edit", "./src\\a.rs", "@@ -1,1 +1,2 @@\n-old\n+n1\n+n2");
    push_tc(&mut state, "2", "edit", "src/b.rs", "@@ -1,0 +1,1 @@\n+b");
    push_tc(&mut state, "3", "edit", "src/c.rs", "@@ -1,0 +1,1 @@\n+c");
    push_tc(&mut state, "4", "edit", "src/d.rs", "@@ -1,0 +1,1 @@\n+d");
    push_tc(&mut state, "5", "edit", "src/e.rs", "@@ -1,0 +1,1 @@\n+e");
    push_tc(&mut state, "6", "apply_patch", "src/old.rs -> src/a.rs (+2 more)", "@@ -2,1 +2,1 @@\n-x\n+y");
    push_tc(&mut state, "7", "call_deferred_tool", "edit src/a.rs", "@@ -3,0 +3,1 @@\n+z");
    push_tc(&mut state, "8", "undo_edit", "last_tx --force", "@@ -1,1 +1,0 @@\n-ignored");
    push_tc(&mut state, "9", "call_deferred_tool", "undo_edit last_tx --force", "@@ -1,1 +1,0 @@\n-ignored");
    push_tc(&mut state, "10", "undo_edit", "<invalid undo_edit args>", "@@ -1,1 +1,0 @@\n-ignored");
    push_tc(&mut state, "11", "undo_edit", "src/a.rs", "@@ -4,1 +4,0 @@\n-u");
    push_tc(&mut state, "12", "apply_patch", "old_name.rs -> new_name.rs", "@@ -1,0 +1,2 @@\n+p1\n+p2");

    let files = crate::render::collect_changed_files(&state, 5);
    assert_eq!(files[0], ("new_name.rs".to_string(), 2, 0));
    assert_eq!(files[1], ("a.rs".to_string(), 4, 3));
    assert!(!files.iter().any(|(n, _, _)| n.contains("last_tx") || n.contains("invalid") || n.contains("more)")), "{files:?}");
    assert_eq!(files.len(), 5);
}

#[test]
fn collect_changed_files_filters_errors_respects_turn_scope_splits_patches_and_disambiguates() {
    let mut state = make_test_state();
    let push_tc = |s: &mut InteractiveState, id: &str, name: &str, is_error: bool, args: &str, diff: &str| {
        s.push_item(TranscriptItem::ToolCall {
            id: id.into(),
            name: name.into(),
            status: if is_error { "error" } else { "completed" }.into(),
            is_error,
            args_summary: args.into(),
            output_preview: vec![],
            diff: Some(diff.into()),
            duration_ms: Some(1),
        });
    };

    // Prior-turn edit excluded both when turn_start_idx is None (User boundary) and when Some(idx).
    push_tc(&mut state, "old", "edit", false, "src/old_turn.rs", "@@ -1,0 +1,1 @@\n+old");
    state.push_item(TranscriptItem::User("current turn".into()));
    let turn_start = state.items.len() - 1;
    push_tc(&mut state, "err", "edit", true, "src/failed.rs", "@@ -1,0 +1,5 @@\n+a\n+b\n+c\n+d\n+e");
    push_tc(
        &mut state,
        "patch",
        "apply_patch",
        false,
        "src/a.rs (+1 more)",
        concat!(
            "--- src/a.rs\n",
            "+++ src/a.rs\n",
            "@@ -1,1 +1,2 @@\n",
            "-old\n",
            "+n1\n",
            "+n2\n",
            "--- tests/a.rs\n",
            "+++ tests/a.rs\n",
            "@@ -1,2 +1,1 @@\n",
            "-x\n",
            "-y\n",
            "+z\n",
        ),
    );
    push_tc(&mut state, "nohdr", "apply_patch", false, "src/first.rs (+2 more)", "@@ -1,0 +1,1 @@\n+f");

    let unscoped = crate::render::collect_changed_files(&state, 5);
    assert_eq!(
        unscoped,
        vec![
            ("first.rs (+2)".to_string(), 1, 0),
            ("src/a.rs".to_string(), 2, 1),
            ("tests/a.rs".to_string(), 1, 2),
        ]
    );

    // Mid-turn User message does not hide earlier edits inside turn_start_idx scope.
    state.turn_start_idx = Some(turn_start);
    state.push_item(TranscriptItem::User("steer".into()));
    push_tc(&mut state, "after", "edit", false, "src/after.rs", "@@ -1,0 +1,1 @@\n+s");
    let scoped = crate::render::collect_changed_files(&state, 5);
    assert_eq!(
        scoped,
        vec![
            ("after.rs".to_string(), 1, 0),
            ("first.rs (+2)".to_string(), 1, 0),
            ("src/a.rs".to_string(), 2, 1),
            ("tests/a.rs".to_string(), 1, 2),
        ]
    );

    // Rail strips session.cwd prefix and renders cache hit % without exceeding RAIL_WIDTH.
    let session = make_test_session();
    let abs_after = session.cwd.join("src").join("after.rs").to_string_lossy().into_owned();
    push_tc(&mut state, "abs", "edit", false, &abs_after, "@@ -2,0 +2,1 @@\n+abs");
    state.total_input_tokens = 1000;
    state.total_output_tokens = 200;
    state.total_cache_read_tokens = 800;
    let metrics = crate::render::compute_context_metrics(&state, &session);
    let rail = crate::render::render_side_rail(&state, &session, 30, &metrics);
    let plain_lines: Vec<String> = rail.iter().map(|r| mehh_tui::strip_ansi(&r.text)).collect();
    assert!(plain_lines.iter().all(|l| mehh_tui::visible_width(l) <= crate::render::RAIL_WIDTH), "{plain_lines:?}");
    let joined = plain_lines.join("\n");
    assert!(joined.contains("80% cache"), "{joined}");
    assert_eq!(joined.matches("after.rs").count(), 1, "expected cwd-stripped merge for after.rs:\n{joined}");
    let after_row = plain_lines
        .iter()
        .find(|l| l.contains("after.rs"))
        .expect("missing after.rs row");
    assert!(after_row.contains("+2") && after_row.contains("−0"), "{after_row}");
}

#[test]
fn diff_rendering_handles_large_line_numbers_in_hunk_markers_and_wrap_emphasis() {
    let diff = concat!(
        "diff --git a/a.rs b/a.rs\n",
        "--- a/a.rs\n",
        "+++ b/a.rs\n",
        "@@ -999,4 +999,4 @@\n",
        "---\n",
        "--- comment\n",
        " ctx\n",
        "-old\n",
        "\\ No newline at end of file\n",
        "++y\n",
        "+++ b/not-header\n",
        "+new\n",
        "diff --git a/b.rs b/b.rs\n",
        "--- b/b.rs\n",
        "+++ b/b.rs\n",
    );
    assert_eq!(crate::render::diff_counts(diff), (3, 3));

    let dark = mehh_tui::Theme::dark();
    let mut lines = Vec::new();
    crate::render::render_tool_call_diff_lines(diff, 80, &dark, &mut lines, true);
    let plain_lines: Vec<String> = lines.iter().map(|l| mehh_tui::strip_ansi(l)).collect();
    let joined = plain_lines.join("\n");
    assert!(joined.contains(" 999      │ ---"), "{joined}");
    assert!(joined.contains("1000      │ --- comment"), "{joined}");
    assert!(joined.contains("1001  999 │  ctx"), "{joined}");
    assert!(joined.contains("1002      │ -old"), "{joined}");
    assert!(joined.contains("     1000 │ ++y"), "{joined}");
    assert!(joined.contains("     1001 │ +++ b/not-header"), "{joined}");
    assert!(joined.contains("     1002 │ +new"), "{joined}");
    assert!(plain_lines.iter().any(|l| l.trim() == "\\ No newline at end of file"), "{joined}");
    assert!(!plain_lines.iter().any(|l| l.contains("│ --- b/b.rs") || l.contains("│ +++ b/b.rs")), "{joined}");

    // Every gutter bar `│` aligns at the exact same column for <1000 and >=1000 line numbers.
    let bar_cols: Vec<usize> = plain_lines
        .iter()
        .filter_map(|l| l.find('│').map(|idx| mehh_tui::visible_width(&l[..idx])))
        .collect();
    assert!(bar_cols.len() >= 7, "{plain_lines:?}");
    assert!(bar_cols.iter().all(|&c| c == bar_cols[0]), "misaligned gutters: {bar_cols:?}\n{joined}");

    // Custom theme with hi_bg and empty line_bg emits \x1b[49m so highlight bg doesn't bleed.
    let mut custom = mehh_tui::Theme::dark();
    custom.diff_add_bg = String::new();
    custom.diff_add_hi_bg = "\x1b[48;2;10;60;20m".to_string();
    let emph = crate::render::emphasize_change("+abc_def_ghi", "-abc_XYZ_ghi", &custom, &custom.diff_add_hi_bg, "");
    assert!(emph.contains("\x1b[49m_ghi"), "{emph:?}");

    // NFD Vietnamese combining marks are compared by grapheme cluster, not individual code points.
    let nfd = crate::render::emphasize_change("+vie\u{0323}\u{0302}t", "-vie\u{0302}t", &dark, &dark.diff_add_hi_bg, &dark.diff_add_bg);
    assert!(nfd.contains(&format!("{}{}e\u{0323}\u{0302}{}", dark.diff_add_hi_bg, dark.bold_open(), dark.bold_close())), "{nfd:?}");

    // Wrapping mid-emphasize_change preserves hi_bg & bold on continuation and indents past gutter.
    let wrap_diff = format!(
        "@@ -10,1 +10,1 @@\n-prefix {} suffix\n+prefix {} suffix",
        "alpha_beta_".repeat(5),
        "gamma_delta_".repeat(5),
    );
    let mut wrap_lines = Vec::new();
    crate::render::render_tool_call_diff_lines(&wrap_diff, 64, &dark, &mut wrap_lines, true);
    assert!(wrap_lines.iter().all(|l| mehh_tui::visible_width(l) <= 64), "{wrap_lines:?}");
    let add_rows: Vec<&String> = wrap_lines
        .iter()
        .filter(|l| l.contains(&dark.diff_add_bg))
        .collect();
    assert!(add_rows.len() >= 2, "expected wrapped add line: {add_rows:?}");
    let cont_plain = mehh_tui::strip_ansi(add_rows[1]);
    assert!(cont_plain.starts_with(&" ".repeat(14)), "expected 4 + 10-col continuation indent: {cont_plain:?}");
    let hi_bg_params = dark.diff_add_hi_bg.strip_prefix("\x1b[").unwrap().trim_end_matches('m');
    assert!(
        add_rows[1].contains(hi_bg_params)
            && (add_rows[1].contains("\x1b[1;") || add_rows[1].contains(dark.bold_open())),
        "{add_rows:?}"
    );
    assert!(add_rows[1].ends_with(dark.reset()), "{add_rows:?}");

    // Hunkless +++foo / ---bar (no trailing space) match diff_counts styling.
    let hunkless = "+++foo\n---bar";
    assert_eq!(crate::render::diff_counts(hunkless), (1, 1));
    let mut hl_lines = Vec::new();
    crate::render::render_tool_call_diff_lines(hunkless, 60, &dark, &mut hl_lines, true);
    assert!(hl_lines.iter().any(|l| l.contains(&dark.diff_add_bg) && mehh_tui::strip_ansi(l).contains("+++foo")), "{hl_lines:?}");
    assert!(hl_lines.iter().any(|l| l.contains(&dark.diff_del_bg) && mehh_tui::strip_ansi(l).contains("---bar")), "{hl_lines:?}");
}

#[test]
fn header_job_pluralization_and_approval_header_unicode_and_blank_tool() {
    let session = make_test_session();
    let mut state = make_test_state();
    state.push_item(TranscriptItem::User("jobs".into()));
    let editor = Editor::new().with_prefix(" ❯ ");

    let _j1 = session.subagent_control().register("one".into(), "coding".into(), Default::default());
    let f1 = render_interactive_frame(&state, &editor, &session, 100, 24);
    let h1 = mehh_tui::strip_ansi(&f1[0]);
    assert!(h1.contains("[1 job]") && !h1.contains("[1 jobs]"), "{h1}");

    let _j2 = session.subagent_control().register("two".into(), "review".into(), Default::default());
    let f2 = render_interactive_frame(&state, &editor, &session, 100, 24);
    let h2 = mehh_tui::strip_ansi(&f2[0]);
    assert!(h2.contains("[2 jobs]"), "{h2}");

    // Empty tool name must not emit trailing or double middots; Unicode name must not overflow.
    let (tx, _rx) = tokio::sync::oneshot::channel();
    state.pending_approval = Some(PendingApproval {
        tool_name: "   ".into(),
        args: serde_json::Map::new(),
        reason: "needs check".into(),
        preview: Some("echo ok".into()),
        reply_tx: tx,
    });
    state.selector = Some(Selector {
        kind: SelectorKind::ToolApproval,
        list: SelectList::new(vec![SelectItem::new("allow_once", "Allow once"), SelectItem::new("deny", "Deny")], 4),
        settings_list: None,
    });
    let frame_blank = render_interactive_frame(&state, &editor, &session, 60, 20);
    let plain_blank = mehh_tui::strip_ansi(&frame_blank.join("\n"));
    assert!(!plain_blank.contains("·  ·") && !plain_blank.contains("Tool request  ·  "), "{plain_blank}");
    assert!(frame_blank.iter().all(|l| mehh_tui::visible_width(l) <= 60));

    if let Some(ref mut pending) = state.pending_approval {
        pending.tool_name = "công_cụ_tiếng_việt".into();
    }
    let frame_uni = render_interactive_frame(&state, &editor, &session, 60, 20);
    assert!(frame_uni.iter().all(|l| mehh_tui::visible_width(l) <= 60));
}



fn studio_call(name: &str, path: &str, diff: Option<&str>) -> TranscriptItem {
    TranscriptItem::ToolCall {
        id: path.into(),
        name: name.into(),
        args_summary: path.into(),
        status: "completed".into(),
        is_error: false,
        output_preview: vec![],
        diff: diff.map(str::to_owned),
        duration_ms: Some(2),
    }
}

#[test]
fn studio_review_approval_before_execution() {
    let session = make_test_session();
    let mut state = make_test_state();
    let (reply_tx, _rx) = tokio::sync::oneshot::channel();
    state.is_busy = true;
    state.status = Some("Executing edit...".into());
    state.pending_approval = Some(PendingApproval {
        tool_name: "edit".into(),
        args: serde_json::json!({"path":"src/age.rs","oldText":"age > 18","newText":"age >= 18"})
            .as_object()
            .unwrap()
            .clone(),
        reason: "Check this edit".into(),
        preview: Some("src/age.rs".into()),
        reply_tx,
    });
    state.selector = Some(Selector {
        kind: SelectorKind::ToolApproval,
        list: SelectList::new(
            vec![
                SelectItem::new("allow_once", "Allow once"),
                SelectItem::new("deny", "Deny"),
            ],
            6,
        ),
        settings_list: None,
    });
    let plain = mehh_tui::strip_ansi(
        &render_interactive_frame(&state, &Editor::new(), &session, 80, 24).join("\n"),
    );
    for label in [
        "src/age.rs",
        "- age > 18",
        "+ age >= 18",
        "Enter confirm",
        "Deny",
    ] {
        assert!(plain.contains(label), "{plain}");
    }
    assert!(!plain.contains("Executing") && !plain.contains("y/Enter allow"));
}

#[tokio::test]
async fn studio_review_changes_and_grouping() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let mut editor = Editor::new();
    editor.set_text("nháp");
    for path in ["a.rs", "b.rs", "c.rs"] {
        state.push_item(studio_call("read", path, None));
    }
    let frame = |s: &InteractiveState, session: &AgentSession, w| {
        let rows = render_interactive_frame(s, &editor, session, w, 24);
        assert_eq!(rows.len(), 24);
        assert!(rows.iter().all(|row| mehh_tui::visible_width(row) <= w));
        mehh_tui::strip_ansi(&rows.join("\n"))
    };
    let compact = frame(&state, &session, 120);
    assert!(
        compact.contains("3 reads") && !compact.contains("ACTIVITY"),
        "{compact}"
    );
    state.tools_expanded = true;
    assert!(frame(&state, &session, 80).contains("b.rs"));
    state.push_item(studio_call("write", "new.rs", None));
    assert!(crate::render::collect_changed_files(&state, 5)
        .iter()
        .any(|r| r.0 == "new.rs"));
    state.push_item(studio_call(
        "edit",
        "src/edit.rs",
        Some("@@ -1 +1 @@\n-foo\n+bar"),
    ));
    handle_slash_command("/diff", &mut session, &mut state, None).await;
    for w in [32, 52, 80, 119, 120, 150] {
        let plain = frame(&state, &session, w);
        assert!(
            plain.contains("Diff") && plain.contains("+bar") && plain.contains("Esc"),
            "{plain}"
        );
    }
}

#[test]
fn studio_inspector_navigation_and_priority() {
    let session = make_test_session();
    let mut state = make_test_state();
    let mut editor = Editor::new();
    editor.set_text("Tiếp tục kiểm tra");
    state.push_item(TranscriptItem::Subagent {
        id: "r".into(),
        mode: "review".into(),
        status: "running".into(),
        is_error: false,
        children: vec![SubagentChildRow {
            child_id: "a".into(),
            label: "tool".into(),
            status: "running".into(),
            detail: "read src/main.rs\x1b[2J".into(),
            ..Default::default()
        }],
    });
    state.push_item(studio_call("write", "first.rs", None));
    state.push_item(studio_call(
        "edit",
        "second.rs",
        Some("@@ -1 +1 @@\n-before\n+after"),
    ));
    state.set_theme(Theme::dark().with_color_profile(mehh_tui::ColorProfile::None));
    let screen = |s: &InteractiveState, w, h| {
        let rows = render_interactive_frame(s, &editor, &session, w, h);
        assert_eq!(rows.len(), h);
        assert!(rows.iter().all(|r| mehh_tui::visible_width(r) <= w
            && !r.replace(mehh_tui::CURSOR_MARKER, "").contains('\x1b')));
        rows.join("\n")
    };
    let chat = screen(&state, 120, 16);
    assert!(chat.contains("CHANGED") && chat.contains("second.rs"));
    let pct = crate::render::compute_context_metrics(&state, &session).ctx_pct;
    assert_eq!(
        chat.matches(&ctx_bar(pct, &state.theme)).count(),
        1,
        "keep a single context meter: {chat}"
    );
    assert!(state
        .click_regions
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.action == ClickAction::Inspect(InspectorTab::Diff, Some(2))));
    let keys = Keybindings::default_bindings();
    assert!(crate::events::dispatch_ui_toggle_hotkey(
        "alt+i", &keys, &mut state, &session
    ));
    let agents = screen(&state, 120, 24);
    assert!(agents.contains("[Agents]") && agents.contains("read src/main.rs"));
    state.inspector.handle_key("tab", &state.items);
    assert!(screen(&state, 80, 24).contains("[Files]"));
    state.inspector.handle_key("down", &state.items);
    state.inspector.handle_key("enter", &state.items);
    assert!(screen(&state, 80, 24).contains("first.rs"));
    state.inspector.handle_key("[", &state.items);
    assert!(screen(&state, 80, 24).contains("+after"));
    if let Some(TranscriptItem::ToolCall { diff, .. }) = state.item_mut(2) {
        *diff = Some(format!("{}+last", "+first\n".repeat(50)));
    }
    assert!(!screen(&state, 80, 12).contains("+last"));
    state.inspector.handle_key("end", &state.items);
    assert!(screen(&state, 80, 12).contains("+last"));
    state.inspector.handle_key("tab", &state.items);
    assert!(screen(&state, 80, 24).contains("[Info]"));
    for w in [1, 10, 40, 119, 120, 180] {
        for h in [1, 4, 12, 24] {
            screen(&state, w, h);
        }
    }
    state.inspector.handle_key("escape", &state.items);
    assert!(screen(&state, 80, 24).contains("Tiếp tục kiểm tra"));
}

#[tokio::test]
async fn studio_live_review_does_not_steer_or_hide_approval() {
    use crate::events::{handle_busy_submit_or_notice, BusySubmitOutcome};
    let session = make_test_session();
    let mut state = make_test_state();
    state.is_busy = true;
    assert!(matches!(
        handle_busy_submit_or_notice("/diff", false, true, false, &session, &mut state).await,
        BusySubmitOutcome::Local
    ));
    assert_eq!(state.inspector.tab, Some(InspectorTab::Diff));
    let (reply_tx, _rx) = tokio::sync::oneshot::channel();
    state.pending_approval = Some(PendingApproval {
        tool_name: "write".into(),
        reason: "File write".into(),
        args: serde_json::json!({"path":"test.rs","content":"hello\nworld"})
            .as_object()
            .unwrap()
            .clone(),
        preview: Some("test.rs".into()),
        reply_tx,
    });
    state.selector = Some(Selector {
        kind: SelectorKind::ToolApproval,
        list: SelectList::new(vec![SelectItem::new("deny", "Deny")], 6),
        settings_list: None,
    });
    for w in [52, 80, 120, 150] {
        let frame = render_interactive_frame(&state, &Editor::new(), &session, w, 24);
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(plain.contains("hello") && plain.contains("Deny") && !plain.contains("[Diff]"));
        assert!(state
            .click_regions
            .lock()
            .unwrap()
            .iter()
            .all(|r| matches!(r.action, ClickAction::ApproveToolChoice(_))));
    }
}

#[tokio::test]
async fn studio_click_opens_the_requested_live_job_and_preserves_draft() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let mut editor = Editor::new();
    state.branch_label = Some("feature/demo".into());
    let welcome = render_interactive_frame(&state, &editor, &session, 120, 24);
    assert!(mehh_tui::strip_ansi(&welcome.join("\n")).contains("feature/demo"));
    let control = session.subagent_control();
    for id in ["first", "second"] {
        control.register(id.into(), "review".into(), CancellationToken::new());
    }
    state.push_item(TranscriptItem::User("review".into()));
    editor.set_text("bản nháp");
    render_interactive_frame(&state, &editor, &session, 120, 24);
    let hit = state
        .click_regions
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.action == ClickAction::JobDetail("agent/second".into()))
        .unwrap()
        .clone();
    let mouse = crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: hit.col_start as u16,
        row: hit.row as u16,
        modifiers: crossterm::event::KeyModifiers::NONE,
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let _ = crate::events::handle_mouse_event_inner(
        mouse,
        &mut session,
        &mut state,
        &mut editor,
        &mut WheelScrollAccelerator::default(),
        &Keybindings::default_bindings(),
        &tx,
    )
    .await;
    assert!(matches!(&state.jobs.view, crate::jobs::View::Detail(key) if key.id == "agent/second"));
    crate::jobs::handle_key("escape", &session, &mut state);
    assert!(editor.lines[0].contains("bản nháp"));
    for id in ["first", "second"] {
        control.unregister(id);
    }
}

#[test]
fn inspector_enter_tracks_one_child_through_parallel_tools_and_completion() {
    let session = make_test_session();
    let mut state = make_test_state();
    state.is_busy = true;
    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionStart {
            tool_call_id: "group".into(),
            tool_name: "subagent".into(),
            args: Default::default(),
        },
    );
    let update =
        |s: &mut InteractiveState, id: &str, kind: &str, detail: &str, call: &str, arg: &str| {
            apply_agent_event(
                s,
                &AgentEvent::ToolExecutionUpdate {
                    tool_call_id: "group".into(),
                    tool_name: "subagent".into(),
                    args: Default::default(),
                    partial_result: mehh_agent::AgentToolResult {
                        details: Some(serde_json::json!({"subagent":{
                            "child_id":id, "event_kind":kind, "detail":detail,
                            "tool_call_id":call, "args_summary":arg, "task_summary":"Check parsing"
                        }})),
                        ..Default::default()
                    },
                },
            );
        };
    update(&mut state, "alpha", "tool_started", "read", "1", "other.rs");
    update(&mut state, "beta", "started", "", "", "");
    update(&mut state, "beta", "tool_started", "read", "2", "parser.rs");
    state.inspector.open(InspectorTab::Agents, None);
    let screen = |s: &InteractiveState| {
        mehh_tui::strip_ansi(
            &render_interactive_frame(s, &Editor::new(), &session, 80, 20).join("\n"),
        )
    };
    let control = session.subagent_control();
    for id in ["alpha", "beta"] {
        control.register(id.into(), "research".into(), CancellationToken::new());
    }
    let list = screen(&state);
    assert!(list.contains("Enter"));
    assert_eq!(list.matches("beta").count(), 1);
    assert!(state
        .click_regions
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.action == ClickAction::AgentDetail("beta".into())));
    state.inspector.handle_key("down", &state.items);
    state.inspector.handle_key("enter", &state.items);
    let detail = screen(&state);
    assert!(
        detail.contains("Check parsing")
            && detail.contains("read parser.rs")
            && !detail.contains("other.rs"),
        "{detail}"
    );
    update(
        &mut state,
        "beta",
        "tool_started",
        "grep",
        "3",
        "src/lib.rs\x1b[2J",
    );
    update(&mut state, "beta", "tool_finished", "completed", "2", "");
    let detail = screen(&state);
    assert!(
        detail
            .lines()
            .any(|l| l.contains("completed") && l.contains("read parser.rs")),
        "{detail}"
    );
    assert!(
        detail
            .lines()
            .any(|l| l.contains("running") && l.contains("grep src/lib.rs")),
        "{detail}"
    );
    assert!(!detail.contains("\x1b[2J"));
    update(&mut state, "beta", "tool_finished", "failed", "3", "");
    update(&mut state, "beta", "finished", "", "", "");
    control.unregister("beta");
    assert!(screen(&state).contains("grep src/lib.rs"));
    let wide = render_interactive_frame(&state, &Editor::new(), &session, 132, 26).join("\n");
    assert!(wide.contains("Esc back"));
    assert!(wide.contains("1 agent") && !wide.contains("1 agents"));
    assert!(!wide.contains("Esc to cancel") && !wide.contains("Esc return to draft"));
    for width in [1, 32, 120, 150] {
        let frame = render_interactive_frame(&state, &Editor::new(), &session, width, 16);
        assert_eq!(frame.len(), 16);
        assert!(frame
            .iter()
            .all(|line| mehh_tui::visible_width(line) <= width));
    }
    control.unregister("alpha");
    state.inspector.handle_key("escape", &state.items);
    assert!(screen(&state).contains("other.rs"));
    state.inspector.handle_key("enter", &state.items);
    assert!(screen(&state).contains("parser.rs"));
}

#[test]
fn jobs_enter_shows_current_child_tool() {
    let session = make_test_session();
    let mut state = make_test_state();
    let control = session.subagent_control();
    control.register("unit".into(), "coding".into(), CancellationToken::new());
    state.push_item(TranscriptItem::Subagent {
        id: "batch".into(),
        mode: "coding".into(),
        status: "running".into(),
        is_error: false,
        children: vec![SubagentChildRow {
            child_id: "unit".into(),
            task: "Review parsing".into(),
            tools: [SubagentToolRow {
                call_id: "read1".into(),
                summary: "read src/parser.rs".into(),
                status: "running".into(),
            }]
            .into(),
            ..Default::default()
        }],
    });
    crate::jobs::open(&mut state, &session);
    crate::jobs::handle_key("enter", &session, &mut state);
    let rows = &state.selector.as_ref().unwrap().list.items;
    assert!(rows.iter().any(|r| r.label.contains("read src/parser.rs")));
    control.unregister("unit");
}
