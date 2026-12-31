use crate::*;
use super::{make_test_session, make_test_session_in, make_test_state, temp_dir};

#[test]
fn jobs_render_priority_and_width() {
    let mut session = make_test_session();
    let mut state = make_test_state();
    let _child = session.subagent_control().register(
        "中文/Việ̂t/very-long-directory-name".into(), "review".into(), Default::default(),
    );
    let mut editor = Editor::new();
    editor.set_text("bản nháp");
    let draft_before = editor.text();
    jobs::open(&mut state, &session);
    let sizes = [(40, 12), (80, 24), (100, 30), (160, 40)];
    for (width, height) in sizes {
        let frame = render_interactive_frame(&state, &editor, &session, width, height);
        let plain = mehh_tui::strip_ansi(&frame.join("\n"));
        assert!(plain.contains("Jobs") && plain.contains("review"), "{plain}");
        assert!(frame.iter().all(|l| mehh_tui::visible_width(l) <= width), "{plain}");
    }
    let list_wide = mehh_tui::strip_ansi(&render_interactive_frame(&state, &editor, &session, 100, 24).join("\n"));
    assert!(list_wide.contains("s Steer") && list_wide.contains("x Stop"), "{list_wide}");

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

