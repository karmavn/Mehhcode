use super::*;

#[test]
fn editor_render_excludes_autocomplete() {
    let mut e = Editor::new();
    e.set_autocomplete(vec![SelectItem::new("x", "extra")]);
    let lines = e.render(40);
    assert!(lines.iter().all(|l| !l.contains("extra")), "{lines:?}");
    assert!(e.render_autocomplete(40).iter().any(|l| l.contains("extra")));
}

#[test]
fn visible_window_keeps_cursor_marker_on_long_wrapped_line() {
    let mut e = Editor::new();
    e.lines = vec!["x".repeat(116)];
    e.cursor_row = 0;
    e.cursor_col = 116;
    e.max_lines = 2;
    let lines = e.render(58);
    assert!(
        lines.iter().any(|l| l.contains(CURSOR_MARKER)),
        "cursor marker clipped: {lines:?}"
    );
}

#[test]
fn test_set_autocomplete_replacing_replaces_range_on_accept() {
    let mut editor = Editor::new();
    editor.set_text("check @src/ma");
    assert_eq!(editor.cursor_col, 13);

    editor.set_autocomplete_replacing(vec![SelectItem::new("@src/main.rs ", "src/main.rs")], 6);
    let kb = Keybindings::default_bindings();
    let out = editor.handle_editor_key("tab", &kb);
    assert!(matches!(out, EditorOutput::Changed(_)));
    assert_eq!(editor.text(), "check @src/main.rs ");
    assert_eq!(editor.cursor_col, 19);
    assert!(editor.autocomplete.is_none());
    assert!(editor.autocomplete_replace_start.is_none());
}

#[test]
fn test_set_autocomplete_replacing_handles_multibyte_chars() {
    let mut editor = Editor::new();
    editor.set_text("xem @tệp");
    // Chars: 'x','e','m',' ','@','t','ệ','p' -> '@' at char index 4, cursor at 8
    assert_eq!(editor.cursor_col, 8);
    editor.set_autocomplete_replacing(vec![SelectItem::new("@test.rs", "test.rs")], 4);
    let kb = Keybindings::default_bindings();
    let _ = editor.handle_editor_key("enter", &kb);
    assert_eq!(editor.text(), "xem @test.rs");
}

#[test]
fn test_kill_ring_push_peek_rotate() {
    let mut kr = KillRing::new(3);
    assert_eq!(kr.peek(), None);
    assert_eq!(kr.len(), 0);

    kr.push("entry1", false, false);
    kr.push("entry2", false, false);
    assert_eq!(kr.peek(), Some("entry2"));
    assert_eq!(kr.len(), 2);

    kr.rotate();
    assert_eq!(kr.peek(), Some("entry1"));

    kr.rotate();
    assert_eq!(kr.peek(), Some("entry2"));

    kr.push("entry3", false, false);
    kr.push("entry4", false, false);
    // Exceeds max_entries (3) -> entry1 was oldest and dropped
    assert_eq!(kr.len(), 3);
    assert_eq!(kr.peek(), Some("entry4"));
}

#[test]
fn test_kill_ring_accumulation() {
    let mut kr = KillRing::new(10);
    kr.push("world", true, false);
    // Prepend accumulation (e.g. backward delete)
    kr.push("hello ", true, true);
    assert_eq!(kr.peek(), Some("hello world"));
    assert_eq!(kr.len(), 1);

    // Append accumulation (e.g. forward kill)
    kr.push("!", false, true);
    assert_eq!(kr.peek(), Some("hello world!"));
    assert_eq!(kr.len(), 1);
}

#[test]
fn test_yank_and_yank_pop_cycle() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();

    editor.set_text("line1\nline2\nline3");
    editor.cursor_row = 0;
    editor.cursor_col = 0;

    // Kill line1 to end
    let _ = editor.handle_editor_key("ctrl+k", &kb);
    assert_eq!(editor.kill_ring.peek(), Some("line1"));

    // Move to line2 (resets last_action)
    let _ = editor.handle_editor_key("down", &kb);
    editor.cursor_col = 0;

    // Kill line2 to end
    let _ = editor.handle_editor_key("ctrl+k", &kb);
    assert_eq!(editor.kill_ring.peek(), Some("line2"));
    assert_eq!(editor.kill_ring.len(), 2);

    // Clear editor and test yank
    editor.clear();
    assert_eq!(editor.text(), "");

    // Yank pastes most recent: "line2"
    let _ = editor.handle_editor_key("ctrl+y", &kb);
    assert_eq!(editor.text(), "line2");

    // YankPop cycles to "line1"
    let _ = editor.handle_editor_key("alt+y", &kb);
    assert_eq!(editor.text(), "line1");

    // YankPop cycles back to "line2"
    let _ = editor.handle_editor_key("alt+y", &kb);
    assert_eq!(editor.text(), "line2");
}

#[test]
fn test_word_navigation_punctuation() {
    let text = "foo.bar(baz)";
    // Forward navigation
    let p1 = find_word_forward(text, 0); // "foo"
    assert_eq!(p1, 3);
    let p2 = find_word_forward(text, p1); // "."
    assert_eq!(p2, 4);
    let p3 = find_word_forward(text, p2); // "bar"
    assert_eq!(p3, 7);
    let p4 = find_word_forward(text, p3); // "("
    assert_eq!(p4, 8);
    let p5 = find_word_forward(text, p4); // "baz"
    assert_eq!(p5, 11);
    let p6 = find_word_forward(text, p5); // ")"
    assert_eq!(p6, 12);

    // Backward navigation
    let b1 = find_word_backward(text, 12); // skips ")"
    assert_eq!(b1, 11);
    let b2 = find_word_backward(text, b1); // skips "baz"
    assert_eq!(b2, 8);
    let b3 = find_word_backward(text, b2); // skips "("
    assert_eq!(b3, 7);
    let b4 = find_word_backward(text, b3); // skips "bar"
    assert_eq!(b4, 4);
    let b5 = find_word_backward(text, b4); // skips "."
    assert_eq!(b5, 3);
    let b6 = find_word_backward(text, b5); // skips "foo"
    assert_eq!(b6, 0);
}

#[test]
fn test_word_navigation_atomic_paste() {
    let text = "alpha [paste #1 +12 lines] omega";
    // From end of text (32), word backward lands on start of "omega" (27)
    let b1 = find_word_backward(text, 32);
    assert_eq!(b1, 27);
    // From start of "omega" (27), skips space (26), hits paste marker -> jumps to start (6)
    let b2 = find_word_backward(text, 27);
    assert_eq!(b2, 6);

    // Forward from 6 jumps past entire paste marker to 26
    let f1 = find_word_forward(text, 6);
    assert_eq!(f1, 26);

    // Test atomic backspace in editor
    let mut editor = Editor::new();
    editor.set_text(text);
    editor.cursor_col = 26; // right after paste marker
    let kb = Keybindings::default_bindings();
    let _ = editor.handle_editor_key("backspace", &kb);
    assert_eq!(editor.text(), "alpha  omega");
    assert_eq!(editor.cursor_col, 6);
}

#[test]
fn test_consecutive_backward_word_kills_accumulate_in_reading_order() {
    let mut editor = Editor::new();
    editor.set_text("one two");
    editor.cursor_col = 7;
    let kb = Keybindings::default_bindings();

    // Delete "two"
    let _ = editor.handle_editor_key("ctrl+w", &kb);
    assert_eq!(editor.kill_ring.peek(), Some("two"));

    // Delete " " then "one" without moving cursor in between
    let _ = editor.handle_editor_key("ctrl+w", &kb);
    // Accumulated in reading order: "one " + "two" = "one two"
    assert_eq!(editor.kill_ring.peek(), Some("one two"));

    editor.clear();
    let _ = editor.handle_editor_key("ctrl+y", &kb);
    assert_eq!(editor.text(), "one two");
}

#[test]
fn test_delete_word_forward_keybinding() {
    let mut editor = Editor::new();
    editor.set_text("first second");
    editor.cursor_col = 0;
    let kb = Keybindings::default_bindings();

    // alt+d deletes "first" forward
    let _ = editor.handle_editor_key("alt+d", &kb);
    assert_eq!(editor.text(), " second");
    assert_eq!(editor.kill_ring.peek(), Some("first"));
}

#[test]
fn test_autocomplete_page_up_page_down() {
    let mut editor = Editor::new();
    let items: Vec<SelectItem> = (0..10)
        .map(|i| SelectItem::new(format!("item_{i}"), format!("Item {i}")))
        .collect();
    editor.set_autocomplete(items);
    let kb = Keybindings::default_bindings();

    assert_eq!(editor.autocomplete.as_ref().unwrap().selected, 0);

    let _ = editor.handle_editor_key("pagedown", &kb);
    assert_eq!(editor.autocomplete.as_ref().unwrap().selected, 5);

    let _ = editor.handle_editor_key("pageup", &kb);
    assert_eq!(editor.autocomplete.as_ref().unwrap().selected, 0);
}

#[test]
fn plus_key_inserts_plus_character() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();
    let out = editor.handle_editor_key("+", &kb);
    assert!(matches!(out, EditorOutput::Changed(_)), "output: {out:?}");
    assert_eq!(editor.text(), "+");
}

#[test]
fn enter_with_empty_autocomplete_does_not_submit() {
    let mut editor = Editor::new();
    editor.set_text("draft");
    editor.set_autocomplete(Vec::new());
    let kb = Keybindings::default_bindings();

    let out = editor.handle_editor_key("enter", &kb);
    assert!(!matches!(out, EditorOutput::Submit(_)), "output: {out:?}");
    assert!(editor.autocomplete.is_none());
}

#[test]
fn history_recall_restores_in_progress_draft() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();
    editor.history.push("old entry".to_string());
    for c in "draft".chars() {
        editor.handle_editor_key(&c.to_string(), &kb);
    }
    assert_eq!(editor.text(), "draft");

    let _ = editor.handle_editor_key("up", &kb);
    assert_eq!(editor.text(), "old entry");

    let _ = editor.handle_editor_key("down", &kb);
    assert_eq!(editor.text(), "draft");
}

#[test]
fn typing_coalesces_word_chars_into_single_undo_and_caps_stack() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();

    for ch in "hello".chars() {
        editor.handle_editor_key(&ch.to_string(), &kb);
    }
    assert_eq!(editor.text(), "hello");
    assert_eq!(editor.undo_stack.len(), 1);

    editor.handle_editor_key(" ", &kb);
    for ch in "world".chars() {
        editor.handle_editor_key(&ch.to_string(), &kb);
    }
    assert_eq!(editor.text(), "hello world");
    assert_eq!(editor.undo_stack.len(), 3);

    assert!(editor.undo());
    assert_eq!(editor.text(), "hello ");

    for i in 0..(MAX_UNDO_SNAPSHOTS + 25) {
        editor.set_text(&format!("v{i}"));
    }
    assert_eq!(editor.undo_stack.len(), MAX_UNDO_SNAPSHOTS);
}

#[test]
fn cr_and_crlf_line_endings_normalize_to_newlines() {
    let mut editor = Editor::new();
    editor.set_text("a\rb\r\nc");
    assert_eq!(editor.lines, vec!["a", "b", "c"]);
    assert_eq!(editor.text(), "a\nb\nc");

    editor.clear();
    editor.insert_text("one\rtwo\r\nthree");
    assert_eq!(editor.lines, vec!["one", "two", "three"]);
    assert_eq!(editor.text(), "one\ntwo\nthree");

    // Large CR-delimited paste collapses properly (>10 lines)
    editor.clear();
    let big_cr = (1..=12).map(|i| format!("l{i}")).collect::<Vec<_>>().join("\r");
    editor.insert_text(&big_cr);
    assert!(editor.lines[0].contains("[paste #1 +12 lines]"));
    assert!(!editor.text().contains('\r'));

    // Yank with CR normalizes across lines
    editor.clear();
    editor.kill_ring.push("x\ry\r\nz", false, false);
    assert!(editor.yank());
    assert_eq!(editor.lines, vec!["x", "y", "z"]);
}

#[test]
fn clear_wipes_undo_stack_so_secrets_cannot_be_resurrected() {
    let mut editor = Editor::new();
    editor.insert_text("/login openai sk-secret-token");
    assert!(!editor.undo_stack.is_empty());

    editor.clear();
    assert!(editor.undo_stack.is_empty());
    assert!(!editor.undo());
    assert_eq!(editor.text(), "");
}

#[test]
fn scrub_last_history_if_pops_only_when_predicate_matches() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();

    editor.set_text("normal prompt");
    let _ = editor.handle_editor_key("enter", &kb);
    editor.set_text("/login openai sk-secret");
    let _ = editor.handle_editor_key("enter", &kb);
    assert_eq!(editor.history.len(), 2);

    editor.scrub_last_history_if(|entry| entry.starts_with("/login "));
    assert_eq!(editor.history, vec!["normal prompt".to_string()]);

    // Predicate false -> preserves remaining entry
    editor.scrub_last_history_if(|entry| entry.starts_with("/login "));
    assert_eq!(editor.history, vec!["normal prompt".to_string()]);
}

#[test]
fn render_with_options_strips_escape_and_bidi_sequences_preserving_cursor_and_paste_chip() {
    let theme = Theme::dark();
    let mut editor = Editor::new().with_prefix("> ");
    let big_paste = (1..=12)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    editor.insert_text(&big_paste);
    editor.insert_text(" \x1b]52;c;ZHVtbXk=\x07\x1b[31mred\x1b_Gevil\x1b\\\u{202e}tail");
    // Insert a second line (non-cursor row when cursor moves back to row 0, or keep row 0 non-cursor)
    editor.insert_text("\n\x1b]0;title\x07\x1b[32mnext\u{202e}line");
    // Place cursor on row 1 between "next" and "line"
    editor.cursor_row = 1;
    editor.cursor_col = editor.lines[1].chars().count() - 4;

    let rendered = editor.render_with_options(120, &theme, 10);
    let joined = rendered.join("\n");

    assert!(!joined.contains("\x1b]52;"), "OSC 52 leaked: {joined:?}");
    assert!(!joined.contains("\x1b]0;"), "OSC 0 leaked: {joined:?}");
    assert!(!joined.contains("\x1b[31m"), "CSI color leaked: {joined:?}");
    assert!(!joined.contains("\x1b[32m"), "CSI color leaked: {joined:?}");
    assert!(!joined.contains("\x1b_Gevil"), "APC leaked: {joined:?}");
    assert!(!joined.contains('\u{202e}'), "Bidi override leaked: {joined:?}");

    assert!(joined.contains(CURSOR_MARKER), "CURSOR_MARKER missing: {joined:?}");
    let expected_chip = theme.fg(&theme.accent, "[paste #1 +12 lines]");
    assert!(joined.contains(&expected_chip),
        "colorized paste chip missing: {joined:?}"
    );
    assert!(joined.contains("redtail"), "sanitized text missing: {joined:?}");
}

#[test]
fn c1_ctrl_y_up_alt_y_three_line_yank_one_line_history_does_not_panic() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();
    editor.kill_ring.push("older", false, false);
    editor.kill_ring.push("line1\nline2\nline3", false, false);
    editor.history.push("single line history".to_string());

    // Ctrl+Y -> yanks 3 lines
    let out = editor.handle_editor_key("ctrl+y", &kb);
    assert!(matches!(out, EditorOutput::Changed(_)));
    assert_eq!(editor.lines.len(), 3);

    // Ctrl+P (HistoryPrev) jumps straight to 1-line history; Alt+Y must not panic or yank_pop
    let _ = editor.handle_editor_key("ctrl+p", &kb);
    assert_eq!(editor.text(), "single line history");
    let pop_out = editor.handle_editor_key("alt+y", &kb);
    assert_eq!(pop_out, EditorOutput::None);
    assert_eq!(editor.text(), "single line history");

    // Also test Ctrl+Y -> Up -> Up -> Up -> Alt+Y
    editor.clear();
    let _ = editor.handle_editor_key("ctrl+y", &kb);
    assert_eq!(editor.cursor_row, 2);
    let _ = editor.handle_editor_key("up", &kb);
    let _ = editor.handle_editor_key("up", &kb);
    let _ = editor.handle_editor_key("up", &kb);
    assert_eq!(editor.text(), "single line history");
    let pop_out2 = editor.handle_editor_key("alt+y", &kb);
    assert_eq!(pop_out2, EditorOutput::None);
    assert_eq!(editor.text(), "single line history");

    // Direct delete_yanked_text clamp when buffer has fewer lines than yank
    editor.clear();
    assert!(editor.yank());
    editor.lines = vec!["only".to_string()];
    editor.cursor_row = 0;
    editor.cursor_col = 4;
    assert!(editor.yank_pop());
}

#[test]
fn c1_clear_keeps_paste_counter_monotonic() {
    let mut editor = Editor::new();
    let big1 = (1..=12).map(|i| format!("a{i}")).collect::<Vec<_>>().join("\n");
    let big2 = (1..=12).map(|i| format!("b{i}")).collect::<Vec<_>>().join("\n");
    editor.insert_text(&big1);
    assert!(editor.lines[0].contains("[paste #1 +12 lines]"));

    editor.clear();
    editor.insert_text(&big2);
    assert!(
        editor.lines[0].contains("[paste #2 +12 lines]"),
        "paste_counter must remain monotonic across clear(): {:?}",
        editor.lines
    );
}

#[test]
fn c1_history_next_pushes_undo_and_preserves_undo_and_pastes() {
    let mut editor = Editor::new();
    let big = (1..=12).map(|i| format!("p{i}")).collect::<Vec<_>>().join("\n");
    editor.insert_text(&big);
    editor.history.push("hist1".to_string());

    editor.history_prev();
    assert_eq!(editor.text(), "hist1");
    let undo_before_next = editor.undo_stack.len();

    // Clear history_draft to exercise the fallback branch of history_next()
    editor.history_draft = None;
    editor.history_next();
    assert_eq!(editor.text(), "");
    assert_eq!(
        editor.undo_stack.len(),
        undo_before_next + 1,
        "history_next must push undo instead of clearing undo_stack"
    );
    assert!(editor.undo());
    assert_eq!(editor.text(), "hist1");
    assert!(editor.undo());
    assert_eq!(editor.text(), big, "pastes map must survive history_next");
}

#[test]
fn c1_last_action_reset_on_edits_and_navigation() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();
    editor.kill_ring.push("a", false, false);
    editor.kill_ring.push("b", false, false);
    editor.history.push("h".to_string());

    editor.yank();
    assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
    editor.set_text("x");
    assert_eq!(editor.last_action, None);

    editor.yank();
    assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
    editor.insert_text("y");
    assert_eq!(editor.last_action, None);

    editor.yank();
    assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
    editor.replace_current_line_range(0, "z");
    assert_eq!(editor.last_action, None);

    editor.yank();
    assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
    editor.history_prev();
    assert_eq!(editor.last_action, None);

    editor.yank();
    assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
    editor.history_next();
    assert_eq!(editor.last_action, None);

    editor.yank();
    assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
    let _ = editor.handle_editor_key("shift+enter", &kb);
    assert_eq!(editor.last_action, None);

    editor.yank();
    assert_eq!(editor.last_action, Some(EditorLastAction::Yank));
    editor.set_autocomplete(vec![SelectItem::new("id", "label")]);
    let _ = editor.handle_editor_key("enter", &kb);
    assert_eq!(editor.last_action, None);
}

#[test]
fn editor_noop_keys_skip_undo_and_changed_and_paste_marker_keeps_color() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();
    editor.set_text("abc");
    let undo_before = editor.undo_stack.len();
    assert_eq!(editor.handle_editor_key("up", &kb), EditorOutput::None);
    assert_eq!(editor.handle_editor_key("down", &kb), EditorOutput::None);
    assert_eq!(editor.handle_editor_key("ctrl+k", &kb), EditorOutput::None);
    editor.cursor_col = 0;
    assert_eq!(editor.handle_editor_key("ctrl+u", &kb), EditorOutput::None);
    assert_eq!(editor.undo_stack.len(), undo_before);

    // Non-numeric literal `[paste #foo]` stays uncolored; valid marker with cursor inside keeps accent color.
    let theme = Theme::dark();
    let lit = editor.colorize_paste_markers_with_theme("say [paste #foo]", &theme);
    assert_eq!(lit, "say [paste #foo]");
    let cur_in_marker = format!("[paste #1{}: 3 lines]", crate::tui::CURSOR_MARKER);
    let colored = editor.colorize_paste_markers_with_theme(&cur_in_marker, &theme);
    assert!(
        colored.contains(&theme.accent),
        "valid paste marker with cursor inside must remain colored: {colored:?}"
    );
}

#[test]
fn submit_caps_history_at_max_entries() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();
    let total = MAX_HISTORY_ENTRIES + 25;
    for i in 0..total {
        editor.set_text(&format!("prompt-{i}"));
        let out = editor.handle_editor_key("enter", &kb);
        assert!(matches!(out, EditorOutput::Submit(_)));
    }
    assert_eq!(editor.history.len(), MAX_HISTORY_ENTRIES);
    assert_eq!(editor.history.first().map(String::as_str), Some("prompt-25"));
    assert_eq!(
        editor.history.last().map(String::as_str),
        Some(&*format!("prompt-{}", total - 1))
    );
    assert!(editor.history_idx.is_none());

    assert_eq!(
        editor.handle_editor_key("up", &kb),
        EditorOutput::Changed(format!("prompt-{}", total - 1))
    );
    assert_eq!(editor.text(), format!("prompt-{}", total - 1));
    assert_eq!(
        editor.handle_editor_key("down", &kb),
        EditorOutput::Changed(String::new())
    );
    assert_eq!(editor.text(), "");
    assert!(editor.history_idx.is_none());

    assert_eq!(
        editor.handle_editor_key("up", &kb),
        EditorOutput::Changed(format!("prompt-{}", total - 1))
    );
    let resubmitted = editor.handle_editor_key("enter", &kb);
    assert!(matches!(resubmitted, EditorOutput::Submit(_)));
    assert_eq!(editor.history.len(), MAX_HISTORY_ENTRIES);
    assert!(editor.history_idx.is_none());
}

#[test]
fn strict_paste_marker_parser_and_delete_yanked_text_and_kill_ring_fifo() {
    // 1. Unclosed "[paste #x" before valid "[paste #1 +12 lines]" must not swallow real paste
    let mut editor = Editor::new();
    let big = (1..=12).map(|i| format!("row{i}")).collect::<Vec<_>>().join("\n");
    editor.insert_text("prefix [paste #x ");
    editor.insert_text(&big);
    assert!(editor.text().contains("row12"), "real paste skipped: {}", editor.text());

    // Arbitrary "[paste #1 note\nline2 arr[0]]" must NOT expand or delete atomically
    editor.set_text("prefix [paste #1 note\nline2 arr[0]]");
    assert!(editor.text().contains("[paste #1 note"), "{}", editor.text());
    assert!(find_paste_markers("a [paste #1 random] b").is_empty());

    // 2. delete_yanked_text when buffer has fewer lines than yank must NOT delete below cursor_row
    let mut e2 = Editor::new();
    e2.kill_ring.push("a\nb\nc", false, false);
    e2.lines = vec!["only".to_string(), "keep_below".to_string()];
    e2.cursor_row = 0;
    e2.cursor_col = 4;
    e2.delete_yanked_text();
    assert_eq!(e2.lines, vec!["onl".to_string(), "keep_below".to_string()]);

    // 3. KillRing rotate() then push() over max_entries evicts oldest, not newest
    let mut kr = KillRing::new(3);
    kr.push("oldest", false, false);
    kr.push("middle", false, false);
    kr.push("newest", false, false);
    kr.rotate();
    assert_eq!(kr.peek(), Some("middle"));
    kr.push("brand_new", false, false);
    assert_eq!(kr.peek(), Some("brand_new"));
    kr.rotate();
    assert_eq!(kr.peek(), Some("newest"), "newest must not have been evicted");
}

#[test]
fn editor_input_controls_graphemes_atomic_cursor_autocomplete_and_render_edge_cases() {
    let mut editor = Editor::new();
    let kb = Keybindings::default_bindings();

    // Reject raw control chars; accept multi-codepoint graphemes (VS16, ZWJ, NFD)
    for ctrl in ["\x1b", "\x00", "\r", "\x7f"] {
        assert_eq!(editor.handle_editor_key(ctrl, &kb), EditorOutput::None);
    }
    assert_eq!(editor.text(), "");
    for g in ["❤️", "e\u{0301}", "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"] {
        assert!(matches!(editor.handle_editor_key(g, &kb), EditorOutput::Changed(_)));
    }
    assert_eq!(editor.text(), "❤️e\u{0301}\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");

    // CursorLeft / CursorRight jump over atomic paste markers
    editor.clear();
    let big = (1..=12).map(|i| format!("l{i}")).collect::<Vec<_>>().join("\n");
    editor.insert_text("a ");
    editor.insert_text(&big);
    editor.insert_text(" b");
    let end_col = editor.cursor_col;
    let _ = editor.handle_editor_key("left", &kb); // before 'b'
    let _ = editor.handle_editor_key("left", &kb); // before ' ' -> at end of marker
    let _ = editor.handle_editor_key("left", &kb); // jumps to start of marker (col 2)
    assert_eq!(editor.cursor_col, 2);
    let _ = editor.handle_editor_key("right", &kb); // jumps back past entire marker
    assert_eq!(editor.cursor_col, end_col - 2);

    // Component::handle_key returns true for navigation/autocomplete and "return" accepts autocomplete
    assert!(editor.handle_key("left"));
    editor.set_text("check @ma");
    editor.set_autocomplete_replacing(vec![SelectItem::new("@main.rs", "main.rs")], 6);
    assert!(editor.handle_key("down"));
    let ac_out = editor.handle_editor_key("return", &kb);
    assert_eq!(ac_out, EditorOutput::Changed("check @main.rs".to_string()));
    assert!(editor.autocomplete.is_none());

    // Moving cursor before replace_start clears autocomplete
    editor.set_autocomplete_replacing(vec![SelectItem::new("@main.rs", "main.rs")], 6);
    let _ = editor.handle_editor_key("home", &kb);
    assert!(editor.autocomplete.is_none());

    // undo() resets history_idx; render_with_options handles width==0 and sanitizes prefix
    editor.history.push("hist1".to_string());
    let _ = editor.handle_editor_key("up", &kb);
    assert!(editor.history_idx.is_some());
    assert!(editor.undo());
    assert!(editor.history_idx.is_none());

    let dirty_ed = Editor::new().with_prefix("\x1b]0;pwn\x07mehh> ");
    assert!(dirty_ed.render_with_options(0, &Theme::dark(), 5).is_empty());
    let lines = dirty_ed.render_with_options(40, &Theme::dark(), 5);
    assert!(!lines.join("\n").contains("\x1b]0;"));

    // OOB cursor_row and max_lines = usize::MAX - 1 must not overflow or panic
    let mut oob_ed = Editor::new();
    oob_ed.lines = vec!["a".into(), "b".into(), "c".into()];
    oob_ed.cursor_row = 99;
    assert!(!oob_ed.render_with_options(20, &Theme::dark(), usize::MAX - 1).is_empty());
    assert!(!oob_ed.render_with_options(20, &Theme::dark(), 2).is_empty());

    // Ctrl+P (HistoryPrev) clears open autocomplete on row 0
    let mut ac_hist_ed = Editor::new();
    ac_hist_ed.history.push("recalled".to_string());
    ac_hist_ed.set_text("@fi");
    ac_hist_ed.set_autocomplete_replacing(vec![SelectItem::new("@file.rs", "file.rs")], 0);
    let _ = ac_hist_ed.handle_editor_key("ctrl+p", &kb);
    assert_eq!(ac_hist_ed.text(), "recalled");
    assert!(ac_hist_ed.autocomplete.is_none());

    // Enter submits on the first press when selected autocomplete id already matches buffer
    let mut exact_ed = Editor::new();
    exact_ed.set_text("/connect openai");
    exact_ed.set_autocomplete_replacing(
        vec![
            SelectItem::new("openai", "openai"),
            SelectItem::new("openai-codex", "openai-codex"),
        ],
        9,
    );
    let first_enter = exact_ed.handle_editor_key("enter", &kb);
    assert_eq!(first_enter, EditorOutput::Submit("/connect openai".to_string()));
    assert!(exact_ed.autocomplete.is_none());

    // Grapheme-aware Left/Right/Backspace/Delete for ZWJ emoji, variation selector, and NFD
    let mut g_ed = Editor::new();
    assert_eq!(g_ed.handle_editor_key_action("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}", &kb), EditorKeyAction::Changed);
    assert_eq!(g_ed.handle_editor_key_action("❤️", &kb), EditorKeyAction::Changed);
    assert_eq!(g_ed.handle_editor_key_action("e\u{0301}", &kb), EditorKeyAction::Changed);
    let end_c = g_ed.cursor_col;
    let _ = g_ed.handle_editor_key_action("left", &kb); // skips whole NFD e\u{0301}
    assert_eq!(g_ed.cursor_col, end_c - 2);
    let _ = g_ed.handle_editor_key_action("left", &kb); // skips whole ❤️
    assert_eq!(g_ed.cursor_col, end_c - 4);
    let rendered_mid = g_ed.render_with_options(40, &Theme::dark(), 5).join("\n");
    assert!(
        rendered_mid.contains(&format!("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}{CURSOR_MARKER}❤️")),
        "cursor split multi-codepoint grapheme: {rendered_mid:?}"
    );
    let _ = g_ed.handle_editor_key_action("right", &kb);
    assert_eq!(g_ed.cursor_col, end_c - 2);
    assert_eq!(g_ed.handle_editor_key_action("backspace", &kb), EditorKeyAction::Changed);
    assert_eq!(g_ed.text(), "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}e\u{0301}");
    assert_eq!(g_ed.handle_editor_key_action("delete", &kb), EditorKeyAction::Changed);
    assert_eq!(g_ed.text(), "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");
    assert_eq!(g_ed.handle_editor_key_action("backspace", &kb), EditorKeyAction::Changed);
    assert_eq!(g_ed.text(), "");
    // Backspace/Delete with OOB cursor_col or empty buffer
    let mut noop_ed = Editor::new();
    noop_ed.lines = vec!["hi".into()];
    noop_ed.cursor_col = 99;
    assert_eq!(noop_ed.handle_editor_key_action("backspace", &kb), EditorKeyAction::Changed);
    assert_eq!(noop_ed.text(), "h");

    // OOB cursor_row still renders CURSOR_MARKER on clamped row
    let mut oob_cursor = Editor::new();
    oob_cursor.lines = vec!["a".into(), "b".into()];
    oob_cursor.cursor_row = 99;
    let oob_rendered = oob_cursor.render_with_options(20, &Theme::dark(), 5);
    assert!(
        oob_rendered.iter().any(|l| l.contains(CURSOR_MARKER)),
        "OOB cursor_row dropped CURSOR_MARKER: {oob_rendered:?}"
    );

    // Rebound Submit with already_exact submits via custom Submit binding & ignores rebound "enter"
    let mut custom_kb = Keybindings::default_bindings();
    custom_kb.apply_overrides([
        (TuiAction::Submit, vec!["ctrl+enter".into()]),
        (TuiAction::Newline, vec!["enter".into()]),
    ]);
    let mut rebind_ed = Editor::new();
    rebind_ed.set_text("/connect openai");
    rebind_ed.set_autocomplete_replacing(vec![SelectItem::new("openai", "openai")], 9);
    assert_eq!(
        rebind_ed.handle_editor_key_action("ctrl+enter", &custom_kb),
        EditorKeyAction::Submit("/connect openai".to_string())
    );
    rebind_ed.set_text("/connect op");
    rebind_ed.set_autocomplete_replacing(vec![SelectItem::new("openai", "openai")], 9);
    assert_eq!(
        rebind_ed.handle_editor_key_action("enter", &custom_kb),
        EditorKeyAction::Changed
    );
    assert_eq!(rebind_ed.text(), "/connect openai");

    // OOB cursor_col on non-ASCII line clamps before CursorLeft (matching ASCII)
    let mut oob_left = Editor::new();
    oob_left.lines = vec!["éé".into()];
    oob_left.cursor_col = 99;
    let _ = oob_left.handle_editor_key_action("left", &kb);
    assert_eq!(oob_left.cursor_col, 1);
}

#[test]
fn cursor_up_down_respects_vietnamese_nfd_graphemes_and_cjk_display_columns() {
    let kb = Keybindings::default_bindings();
    let mut ed = Editor::new();
    // NFD Vietnamese: "tie\u{0302}\u{0301}ng" = t + i + e\u{0302}\u{0301} + n + g
    // Line 0: wide CJK "日本語abc" (display widths: 日(2) 本(2) 語(2) a(1) b(1) c(1))
    // Line 1: "x"
    // Line 2: "tie\u{0302}\u{0301}ng vie\u{0323}\u{0302}t"
    ed.set_text("日本語abc\nx\ntie\u{0302}\u{0301}ng vie\u{0323}\u{0302}t");
    ed.cursor_row = 0;
    // Start right after "日本語" (char_col = 3, display col = 6)
    ed.cursor_col = 3;

    // Down into short line "x" clamps to end (1), preserving preferred_display_col (6)
    let _ = ed.handle_editor_key_action("down", &kb);
    assert_eq!(ed.cursor_row, 1);
    assert_eq!(ed.cursor_col, 1);

    // Down into NFD Vietnamese line restores display col 6 -> "tie\u{0302}\u{0301}ng " -> grapheme boundary!
    let _ = ed.handle_editor_key_action("down", &kb);
    assert_eq!(ed.cursor_row, 2);
    let line2 = &ed.lines[2];
    // Must NEVER land inside combining marks e+\u{0302}+\u{0301}
    let is_boundary = unicode_segmentation::UnicodeSegmentation::grapheme_indices(line2.as_str(), true)
        .map(|(byte_idx, _)| line2[..byte_idx].chars().count())
        .chain(std::iter::once(line2.chars().count()))
        .any(|c| c == ed.cursor_col);
    assert!(
        is_boundary,
        "cursor_col {} landed mid-grapheme on {:?}",
        ed.cursor_col,
        line2
    );
    // "t"(1) "i"(1) "e\u{0302}\u{0301}"(1) "n"(1) "g"(1) " "(1) => 6 columns => char_col 8
    assert_eq!(ed.cursor_col, 8);

    // Up twice back to line 0 restores char_col 3 (display col 6 after "日本語")
    let _ = ed.handle_editor_key_action("up", &kb);
    let _ = ed.handle_editor_key_action("up", &kb);
    assert_eq!(ed.cursor_row, 0);
    assert_eq!(ed.cursor_col, 3);
}

#[test]
fn cursor_up_down_navigates_soft_wrapped_rows_within_long_line() {
    let kb = Keybindings::default_bindings();
    let mut ed = Editor::new().with_prefix("> ");
    ed.history.push("older-history".to_string());
    ed.set_text("abcdefghij1234567890");
    // Render at width 12 (prefix "> " takes 2 cols => 10 cols per row => 2 visual rows)
    let _ = ed.render_with_options(12, &Theme::dark(), 5);
    assert_eq!(ed.cursor_row, 0);
    assert_eq!(ed.cursor_col, 20);

    // Up must move from row 1 col 10 -> row 0 col 10 inside the SAME logical line (NOT history)
    let _ = ed.handle_editor_key_action("up", &kb);
    assert_eq!(ed.text(), "abcdefghij1234567890");
    assert_eq!(ed.cursor_row, 0);
    assert!(
        ed.cursor_col <= 10,
        "expected Up to move onto first visual wrapped row, got col {}",
        ed.cursor_col
    );

    // Down must move back to the second visual wrapped row of logical row 0
    let _ = ed.handle_editor_key_action("down", &kb);
    assert_eq!(ed.cursor_row, 0);
    assert!(
        ed.cursor_col >= 10,
        "expected Down to move back onto second visual wrapped row, got col {}",
        ed.cursor_col
    );
}

#[test]
fn interrupt_clear_preserves_undo_snapshot_for_ctrl_z_recovery() {
    let kb = Keybindings::default_bindings();
    let mut ed = Editor::new();
    for ch in "important draft".chars() {
        let s = ch.to_string();
        let _ = ed.handle_editor_key_action(&s, &kb);
    }
    assert_eq!(ed.text(), "important draft");

    // Esc / Interrupt clears the draft...
    let _ = ed.handle_editor_key_action("escape", &kb);
    assert_eq!(ed.text(), "");

    // ...and Ctrl+Z must recover it cleanly.
    let _ = ed.handle_editor_key_action("ctrl+z", &kb);
    assert_eq!(ed.text(), "important draft");
}

#[test]
fn ctrl_r_history_search_filters_and_accepts_previous_prompt() {
    let kb = Keybindings::default_bindings();
    let mut ed = Editor::new();
    ed.set_history(vec![
        "cargo test -p mehh-tui".to_string(),
        "git diff main".to_string(),
        "cargo clippy --no-deps".to_string(),
    ]);
    ed.set_text("current draft");

    let _ = ed.handle_editor_key_action("ctrl+r", &kb);
    for ch in "diff".chars() {
        let s = ch.to_string();
        let _ = ed.handle_editor_key_action(&s, &kb);
    }
    let rendered = ed.render_with_options(80, &Theme::dark(), 5).join("\n");
    assert!(rendered.contains("reverse-i-search"), "{rendered}");
    assert!(rendered.contains("git diff main"), "{rendered}");

    // Esc cancels reverse search and restores original draft
    let _ = ed.handle_editor_key_action("escape", &kb);
    assert_eq!(ed.text(), "current draft");

    // Ctrl+R + filter + Enter accepts matched command into buffer
    let _ = ed.handle_editor_key_action("ctrl+r", &kb);
    for ch in "clippy".chars() {
        let s = ch.to_string();
        let _ = ed.handle_editor_key_action(&s, &kb);
    }
    let _ = ed.handle_editor_key_action("enter", &kb);
    assert_eq!(ed.text(), "cargo clippy --no-deps");
}

#[test]
fn word_wrapped_cursor_up_down_and_paste_undo_after_interrupt() {
    let kb = Keybindings::default_bindings();
    let mut ed = Editor::new().with_prefix("> ");
    ed.history.push("older-history".to_string());
    // At width 12 with "> " (2 cols), wrap_text_with_ansi renders row 0 as "> hello"
    // and continuation row 1 as "world foo" (width 12).
    ed.set_text("hello world foo");
    let rendered = ed.render_with_options(12, &Theme::dark(), 5);
    assert_eq!(rendered.len(), 2, "expected 2 rendered rows: {rendered:?}");
    // Cursor is at end of "world foo" (col 15); pressing Up must stay on logical row 0, visual row 0 ("hello")!
    let _ = ed.handle_editor_key_action("up", &kb);
    assert_eq!(ed.text(), "hello world foo");
    assert_eq!(ed.cursor_row, 0);
    assert!(
        ed.cursor_col <= 6,
        "expected Up from 'world foo' to land on first wrapped row 'hello', got col {}",
        ed.cursor_col
    );

    // Long paste > 10 lines creates collapsed marker; Esc clears; Ctrl+Z must keep paste payload intact!
    let mut paste_ed = Editor::new();
    let long_paste = (0..12).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
    paste_ed.insert_text(&long_paste);
    assert!(paste_ed.lines[0].contains("[paste #"));
    let _ = paste_ed.handle_editor_key_action("escape", &kb);
    assert_eq!(paste_ed.text(), "");
    let _ = paste_ed.handle_editor_key_action("ctrl+z", &kb);
    assert_eq!(
        paste_ed.handle_editor_key_action("enter", &kb),
        EditorKeyAction::Submit(long_paste)
    );
}

#[test]
fn matching_history_entry_case_insensitive_offset_and_unicode() {
    let mut ed = Editor::new();
    assert_eq!(ed.matching_history_entry("", 0), None);
    assert_eq!(ed.matching_history_entry("cargo", 0), None);

    ed.set_history(vec![
        "cargo test -p mehh-tui".to_string(),
        "git diff main".to_string(),
        "cargo clippy --no-deps".to_string(),
        "g\u{00f5} ti\u{1ebf}ng vi\u{1ec7}t".to_string(),
    ]);

    // Empty query cycles newest-to-oldest modulo history len
    assert_eq!(
        ed.matching_history_entry("", 0),
        Some("g\u{00f5} ti\u{1ebf}ng vi\u{1ec7}t")
    );
    assert_eq!(
        ed.matching_history_entry("", 1),
        Some("cargo clippy --no-deps")
    );
    assert_eq!(ed.matching_history_entry("", 3), Some("cargo test -p mehh-tui"));
    assert_eq!(
        ed.matching_history_entry("", 4),
        Some("g\u{00f5} ti\u{1ebf}ng vi\u{1ec7}t")
    );

    // ASCII case-insensitive match with cyclic match_offset
    assert_eq!(
        ed.matching_history_entry("CARGO", 0),
        Some("cargo clippy --no-deps")
    );
    assert_eq!(
        ed.matching_history_entry("CARGO", 1),
        Some("cargo test -p mehh-tui")
    );
    assert_eq!(
        ed.matching_history_entry("CARGO", 2),
        Some("cargo clippy --no-deps")
    );
    assert_eq!(
        ed.matching_history_entry("CLIPPY", 0),
        Some("cargo clippy --no-deps")
    );
    assert_eq!(ed.matching_history_entry("missing-cmd", 0), None);

    // Non-ASCII Unicode case-insensitive match
    assert_eq!(
        ed.matching_history_entry("TI\u{1EBE}NG", 0),
        Some("g\u{00f5} ti\u{1ebf}ng vi\u{1ec7}t")
    );
}

#[test]
fn visual_wrap_chunks_handles_vietnamese_nfd_and_wide_cjk() {
    let nfd = "tie\u{0302}\u{0301}ng vie\u{0323}\u{0302}t";
    assert_eq!(visual_wrap_chunks(nfd, 2, 10), vec![(0, 8, 2), (8, 14, 0)]);

    let mixed_long = "tie\u{0302}\u{0301}ng\u{65e5}\u{672c}\u{8a9e}";
    assert_eq!(visual_wrap_chunks(mixed_long, 0, 8), vec![(0, 8, 0), (8, 10, 0)]);
}

#[test]
fn visual_wrap_chunks_matches_wrap_text_with_ansi_for_cjk_and_long_word_after_prefix() {
    let slice_chunks = |text: &str, chunks: &[(usize, usize, usize)]| -> Vec<String> {
        chunks
            .iter()
            .map(|&(start, end, _)| text.chars().skip(start).take(end - start).collect())
            .collect()
    };

    // Prefix width 2, total width 10: overflowing a prefix-only row must drop that row
    // instead of emitting an empty (0, 0, _) chunk, matching wrap_text_with_ansi.
    for line in ["https://example.com/path", "abcdefghi"] {
        let chunks = visual_wrap_chunks(line, 2, 10);
        assert!(!chunks.is_empty(), "no chunks for {line:?}");
        assert_eq!(chunks[0].2, 0, "prefix-only row must be dropped: {chunks:?}");
        assert!(
            chunks.iter().all(|&(start, end, _)| end > start),
            "non-empty line emitted an empty chunk: {chunks:?}"
        );
        let prefixed = format!("  {line}");
        assert_eq!(
            slice_chunks(line, &chunks),
            wrap_text_with_ansi(&prefixed, 10),
            "chunks for {line:?} must match wrap_text_with_ansi"
        );
    }

    // ASCII + CJK tokenization must split CJK graphemes identically to ANSI wrapping.
    let mixed = "abc日本語テストdef";
    let chunks = visual_wrap_chunks(mixed, 0, 8);
    assert!(
        chunks.iter().all(|&(start, end, _)| end > start),
        "non-empty line emitted an empty chunk: {chunks:?}"
    );
    assert_eq!(
        slice_chunks(mixed, &chunks),
        wrap_text_with_ansi(mixed, 8),
        "CJK chunks must match wrap_text_with_ansi: {chunks:?}"
    );

    // Long first token after a prefix at width 12: the prefix-only row is
    // dropped and the word breaks at full width.
    let alphabet = "abcdefghijklmnopqrstuvwxyz";
    let chunks = visual_wrap_chunks(alphabet, 2, 12);
    assert_eq!(chunks, vec![(0, 12, 0), (12, 24, 0), (24, 26, 0)]);
    assert_eq!(
        slice_chunks(alphabet, &chunks),
        wrap_text_with_ansi(&format!("  {alphabet}"), 12),
        "long-first-token chunks must match wrap_text_with_ansi: {chunks:?}"
    );
}

#[test]
fn up_key_from_wrapped_long_url_after_prefix_escapes_to_previous_line_and_history() {
    let kb = Keybindings::default_bindings();
    let url = "https://example.com/very/long/path";
    let mut ed = Editor::new().with_prefix("> ");
    ed.set_history(vec!["from-history".to_string()]);
    ed.lines = vec!["first".to_string(), url.to_string()];
    ed.cursor_row = 1;
    ed.cursor_col = 12;
    let _ = ed.render_with_options(12, &Theme::dark(), 5);
    assert_eq!(
        visual_wrap_chunks(url, 2, 12),
        vec![(0, 12, 0), (12, 24, 0), (24, 34, 0)]
    );

    // Visual row 1 (second wrapped row) -> row 0 char 0 -> previous logical line.
    let _ = ed.handle_editor_key_action("up", &kb);
    assert_eq!(ed.cursor_row, 1);
    assert_eq!(ed.cursor_col, 0);
    let _ = ed.handle_editor_key_action("up", &kb);
    assert_eq!(ed.cursor_row, 0, "wrapped URL row must escape to previous line");
    assert_eq!(ed.cursor_col, 0);

    // Up from the first line continues into history.
    let _ = ed.handle_editor_key_action("up", &kb);
    assert_eq!(ed.history_idx, Some(0));
    assert_eq!(ed.text(), "from-history");
}

#[test]
fn down_key_walks_wrapped_url_rows_and_clamps_at_last_row() {
    let kb = Keybindings::default_bindings();
    let url = "https://example.com/very/long/path";
    let mut ed = Editor::new().with_prefix("> ");
    ed.lines = vec![url.to_string()];
    ed.cursor_row = 0;
    ed.cursor_col = 0;
    let _ = ed.render_with_options(12, &Theme::dark(), 5);
    assert_eq!(
        visual_wrap_chunks(url, 2, 12),
        vec![(0, 12, 0), (12, 24, 0), (24, 34, 0)]
    );

    let _ = ed.handle_editor_key_action("down", &kb);
    assert_eq!((ed.cursor_row, ed.cursor_col), (0, 12));
    let _ = ed.handle_editor_key_action("down", &kb);
    assert_eq!((ed.cursor_row, ed.cursor_col), (0, 24));
    // Already on the last visual row with no next line: Down stays put.
    let _ = ed.handle_editor_key_action("down", &kb);
    assert_eq!((ed.cursor_row, ed.cursor_col), (0, 24));

    // Up is the exact inverse of the walk down.
    let _ = ed.handle_editor_key_action("up", &kb);
    assert_eq!((ed.cursor_row, ed.cursor_col), (0, 12));
    let _ = ed.handle_editor_key_action("up", &kb);
    assert_eq!((ed.cursor_row, ed.cursor_col), (0, 0));
}

#[test]
fn ctrl_r_accept_resets_history_idx_and_history_draft() {
    let kb = Keybindings::default_bindings();
    let mut ed = Editor::new();
    ed.set_history(vec!["older".to_string(), "newer".to_string()]);
    let _ = ed.handle_editor_key_action("up", &kb);
    assert!(ed.history_idx.is_some());
    assert!(ed.history_draft.is_some());
    assert_eq!(ed.text(), "newer");

    let _ = ed.handle_editor_key_action("ctrl+r", &kb);
    assert!(ed.in_history_search());
    let _ = ed.handle_editor_key_action("enter", &kb);
    assert!(!ed.in_history_search());
    assert_eq!(ed.text(), "newer");
    assert!(
        ed.history_idx.is_none(),
        "accepting Ctrl+R must clear history_idx"
    );
    assert!(
        ed.history_draft.is_none(),
        "accepting Ctrl+R must clear history_draft"
    );

    // Down must not resurrect the stale pre-history-search draft.
    let _ = ed.handle_editor_key_action("down", &kb);
    assert_eq!(ed.text(), "newer");

    // Tab acceptance follows the same cleanup path.
    let _ = ed.handle_editor_key_action("up", &kb);
    let _ = ed.handle_editor_key_action("ctrl+r", &kb);
    let _ = ed.handle_editor_key_action("tab", &kb);
    assert!(ed.history_idx.is_none());
    assert!(ed.history_draft.is_none());
    let _ = ed.handle_editor_key_action("down", &kb);
    assert_eq!(ed.text(), "newer");
}

#[test]
fn decomposed_editor_key_helpers_preserve_contract() {
    let kb = Keybindings::default_bindings();

    // 1. handle_history_search_key: None when inactive + non-trigger, Some when active
    let mut hs_ed = Editor::new();
    hs_ed.set_history(vec!["cargo test".to_string()]);
    assert_eq!(
        hs_ed.handle_history_search_key("a", kb.action_mask("a")),
        None
    );
    assert_eq!(
        hs_ed.handle_history_search_key("ctrl+r", kb.action_mask("ctrl+r")),
        Some((EditorKeyResult::HandledNoChange, None))
    );
    assert!(hs_ed.in_history_search());
    assert_eq!(
        hs_ed.handle_history_search_key("enter", kb.action_mask("enter")),
        Some((EditorKeyResult::Changed, None))
    );
    assert_eq!(hs_ed.text(), "cargo test");

    // 2. handle_autocomplete_key: returns None on already_exact after clearing autocomplete
    let mut ac_ed = Editor::new();
    ac_ed.set_text("/connect openai");
    ac_ed.set_autocomplete_replacing(vec![SelectItem::new("openai", "openai")], 9);
    assert_eq!(
        ac_ed.handle_autocomplete_key("enter", kb.action_mask("enter")),
        None
    );
    assert!(ac_ed.autocomplete.is_none());

    // Non-exact autocomplete returns Some(Changed) on accept, Some(HandledNoChange) on move/esc
    ac_ed.set_text("/connect op");
    ac_ed.set_autocomplete_replacing(
        vec![
            SelectItem::new("openai", "openai"),
            SelectItem::new("openai-codex", "openai-codex"),
        ],
        9,
    );
    assert_eq!(
        ac_ed.handle_autocomplete_key("down", kb.action_mask("down")),
        Some((EditorKeyResult::HandledNoChange, None))
    );
    assert_eq!(
        ac_ed.handle_autocomplete_key("tab", kb.action_mask("tab")),
        Some((EditorKeyResult::Changed, None))
    );
    assert_eq!(ac_ed.text(), "/connect openai-codex");
    assert_eq!(
        ac_ed.handle_autocomplete_key("down", kb.action_mask("down")),
        None
    );

    // 3. handle_cursor_navigation_key
    let mut nav_ed = Editor::new();
    nav_ed.set_text("hello world");
    assert_eq!(
        nav_ed.handle_cursor_navigation_key(kb.action_mask("a")),
        None
    );
    assert_eq!(
        nav_ed.handle_cursor_navigation_key(kb.action_mask("home")),
        Some((EditorKeyResult::HandledNoChange, None))
    );
    assert_eq!(nav_ed.cursor_col, 0);

    // 4. handle_edit_and_kill_ring_key
    let mut edit_ed = Editor::new();
    edit_ed.set_text("hello world");
    assert_eq!(
        edit_ed.handle_edit_and_kill_ring_key(kb.action_mask("a")),
        None
    );
    assert_eq!(
        edit_ed.handle_edit_and_kill_ring_key(kb.action_mask("ctrl+u")),
        Some((EditorKeyResult::Changed, None))
    );
    assert_eq!(edit_ed.text(), "");
    assert_eq!(
        edit_ed.handle_edit_and_kill_ring_key(kb.action_mask("ctrl+y")),
        Some((EditorKeyResult::Changed, None))
    );
    assert_eq!(edit_ed.text(), "hello world");
}

#[test]
#[ignore]
fn cleanup_measure_editor_render() {
    use std::hint::black_box;
    use std::time::Instant;

    let unit = "Vie\u{0323}\u{0302}t \u{6F22}\u{5B57} \u{1F469}\u{200D}\u{1F4BB} cafe\u{0301} ";
    let mut text = String::new();
    while text.chars().count() < 10_000 {
        text.push_str(unit);
    }
    let text: String = text.chars().take(10_000).collect();

    let mut editor = Editor::new().with_prefix("> ");
    editor.set_text(&text);
    let theme = Theme::dark();

    for _ in 0..3 {
        let rows = editor.render_with_options(black_box(80), &theme, 40);
        black_box(rows.len());
    }
    let mut samples = Vec::with_capacity(20);
    let mut row_count = 0usize;
    for _ in 0..20 {
        let start = Instant::now();
        let rows = editor.render_with_options(black_box(80), &theme, 40);
        let elapsed = start.elapsed().as_secs_f64() * 1_000_000.0;
        row_count = black_box(rows.len());
        samples.push(elapsed);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = (samples[9] + samples[10]) / 2.0;
    let p95 = samples[18];
    println!(
        "CLEANUP_MEASURE editor case=10k_mixed_w80 chars={} rows={row_count} median_us={median:.2} p95_us={p95:.2} samples={samples:?}",
        text.chars().count()
    );
}

#[test]
fn cleanup_history_cursor_visible() {
    let theme = Theme::dark();
    let kb = Keybindings::default_bindings();
    let query = "Vie\u{0323}\u{0302}t_cafe\u{0301}_history_query_long_nfd";
    for with_match in [false, true] {
        let mut ed = Editor::new().with_prefix("> ");
        if with_match {
            ed.set_history(vec![format!("{query} matched entry")]);
        }
        let _ = ed.handle_editor_key_action("ctrl+r", &kb);
        for ch in query.chars() {
            let s = ch.to_string();
            let _ = ed.handle_editor_key_action(&s, &kb);
        }
        assert!(
            ed.render_with_options(0, &theme, 1).is_empty(),
            "width 0 must return empty"
        );
        for max_lines in [1usize, 2usize] {
            let rows = ed.render_with_options(8, &theme, max_lines);
            assert!(rows.len() <= max_lines);
            assert_eq!(
                rows.concat().matches(CURSOR_MARKER).count(),
                1,
                "with_match={with_match} max_lines={max_lines}: cursor marker must appear once"
            );
        }
    }
}

#[test]
fn cleanup_wrap_parity() {
    let samples = [
        ("ascii", "> ", "hello world foo bar baz"),
        ("long_prefix", "PROMPT>>> ", "alpha beta gamma"),
        ("url", "> ", "see https://example.com/very/long/path/with/segments end"),
        ("spaces_tabs", "> ", "a          \t   b"),
        ("nfd_vi", "> ", "Vie\u{0323}\u{0302}t cafe\u{0301} hoa\u{0300}"),
        ("zwj", "> ", "dev \u{1F469}\u{200D}\u{1F4BB} code \u{1F469}\u{200D}\u{1F4BB}"),
        ("cjk", "> ", "\u{6F22}\u{5B57}\u{30C6}\u{30B9}\u{30C8}\u{6587}\u{5B57}\u{5217}"),
        ("paste", "> ", "before [paste #1 +12 lines] after"),
    ];
    for (name, prefix, text) in samples {
        let prefix_w = visible_width(prefix);
        let total_chars = text.chars().count();
        for width in [0usize, 1, 2, 8, 80] {
            let chunks = visual_wrap_chunks(text, prefix_w, width);
            assert!(!chunks.is_empty(), "{name} w={width}");
            // Contiguous char coverage [0..total_chars] and grapheme safety.
            let mut prev_end = 0usize;
            for &(start, end, _indent) in &chunks {
                assert_eq!(start, prev_end, "{name} w={width}: gap/overlap in chunks {chunks:?}");
                assert!(end >= start && end <= total_chars, "{name} w={width}: bad bounds");
                // Neither boundary splits a grapheme cluster.
                if end < total_chars {
                    let (byte_pos, _) = char_to_byte_idx(text, end);
                    let is_g_boundary = text
                        .grapheme_indices(true)
                        .any(|(idx, _)| idx == byte_pos);
                    assert!(is_g_boundary, "{name} w={width}: split grapheme at char {end}");
                }
                prev_end = end;
            }
            assert_eq!(prev_end, total_chars, "{name} w={width}: truncated coverage");
        }
    }

    // ANSI style & OSC 8 hyperlink preservation in wrap_text_with_ansi.
    let styled = "\x1b]8;;https://example.test\x07\x1b[32mhello world long text\x1b[0m\x1b]8;;\x07";
    let wrapped = wrap_text_with_ansi(styled, 8);
    assert!(wrapped.len() >= 2);
    for row in &wrapped {
        assert!(row.contains("https://example.test"), "lost OSC 8 link in row: {row:?}");
        assert!(row.contains("\x1b[32m"), "lost SGR color in row: {row:?}");
    }

    // Paste marker atomicity when moving cursor left/right.
    let mut ed = Editor::new();
    ed.set_text("a [paste #1 +5 lines] b");
    ed.cursor_col = 2;
    let kb = Keybindings::default_bindings();
    let _ = ed.handle_editor_key_action("right", &kb);
    assert_eq!(ed.cursor_col, "a [paste #1 +5 lines]".chars().count());
    let _ = ed.handle_editor_key_action("left", &kb);
    assert_eq!(ed.cursor_col, 2);

    // Record exact divergence cases vs wrap_text_with_ansi (whitespace-only tokens > width,
    // prefix_w >= total_width, and trailing space trimming are intentionally different because
    // cursor chunks must stay contiguous over [0..total_chars]).
    let ws_line = "a          b";
    let ansi_ws = wrap_text_with_ansi(ws_line, 4);
    let chunk_ws = visual_wrap_chunks(ws_line, 0, 4);
    assert_ne!(
        ansi_ws.len(),
        chunk_ws.len(),
        "document expected whitespace-drop divergence between wrap_text_with_ansi and visual_wrap_chunks"
    );
    let long_prefix_ansi = wrap_text_with_ansi("PROMPT>>> alpha beta gamma", 8);
    let long_prefix_chunks = visual_wrap_chunks("alpha beta gamma", visible_width("PROMPT>>> "), 8);
    assert_ne!(
        long_prefix_ansi.len(),
        long_prefix_chunks.len(),
        "document expected prefix_w >= total_width divergence between wrap_text_with_ansi and visual_wrap_chunks"
    );

    // Row parity and vertical navigation across multi-row NFD/CJK/ZWJ inputs at width=12, prefix="> ".
    for (name, text) in [
        ("nfd_vi", "Vie\u{0323}\u{0302}t cafe\u{0301} hoa\u{0300}"),
        ("zwj", "dev \u{1F469}\u{200D}\u{1F4BB} code \u{1F469}\u{200D}\u{1F4BB}"),
        ("cjk", "\u{6F22}\u{5B57}\u{30C6}\u{30B9}\u{30C8}\u{6587}\u{5B57}\u{5217}"),
    ] {
        let chunks = visual_wrap_chunks(text, 2, 12);
        assert!(chunks.len() >= 2, "{name}: expected >=2 wrapped rows");
        let mut nav_ed = Editor::new().with_prefix("> ");
        nav_ed.set_text(text);
        let _ = nav_ed.render(12);
        let end_col = nav_ed.cursor_col;
        let _ = nav_ed.handle_editor_key_action("up", &kb);
        assert!(nav_ed.cursor_col < end_col, "{name}: up must move to earlier row");
        let _ = nav_ed.handle_editor_key_action("down", &kb);
        assert_eq!(nav_ed.cursor_col, end_col, "{name}: down must return to bottom row");
    }
}

#[test]
fn editor_review_fixes_vertical_paste_history_grapheme_and_empty_submit() {
    let kb = Keybindings::default_bindings();

    // 1. CursorDown/CursorUp cannot land inside a paste marker.
    let mut ed = Editor::new();
    let long_paste = (0..12).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n");
    ed.insert_text(&long_paste);
    let marker_len = ed.lines[0].chars().count();
    let _ = ed.handle_editor_key_action("shift+enter", &kb);
    ed.insert_text("123456789012");
    assert_eq!(ed.cursor_row, 1);
    ed.cursor_col = 6;
    let _ = ed.handle_editor_key_action("up", &kb);
    assert_eq!(ed.cursor_row, 0);
    assert!(
        ed.cursor_col == 0 || ed.cursor_col == marker_len,
        "cursor landed inside paste marker at col {}",
        ed.cursor_col
    );

    // 2. Editing a recalled history entry clears history_idx so Down does not discard edits.
    let mut ed2 = Editor::new();
    ed2.history.push("old command".into());
    ed2.set_text("draft");
    let _ = ed2.handle_editor_key_action("up", &kb);
    assert_eq!(ed2.text(), "old command");
    let _ = ed2.handle_editor_key_action("!", &kb);
    assert_eq!(ed2.text(), "old command!");
    let _ = ed2.handle_editor_key_action("down", &kb);
    assert_eq!(ed2.text(), "old command!");

    // 3. Ctrl+R Backspace removes a whole multi-codepoint grapheme cluster.
    let mut ed3 = Editor::new();
    let _ = ed3.handle_editor_key_action("ctrl+r", &kb);
    let _ = ed3.handle_editor_key_action("a", &kb);
    let _ = ed3.handle_editor_key_action("e\u{0301}", &kb);
    let _ = ed3.handle_editor_key_action("backspace", &kb);
    assert_eq!(
        ed3.history_search.as_ref().map(|h| h.query.as_str()),
        Some("a")
    );

    // 4. Empty or whitespace-only Enter after Esc preserves undo_stack so Ctrl+Z still recovers the draft.
    let mut ed4 = Editor::new();
    ed4.set_text("important draft");
    let _ = ed4.handle_editor_key_action("escape", &kb);
    assert!(ed4.is_empty());
    let _ = ed4.handle_editor_key_action(" ", &kb);
    let _ = ed4.handle_editor_key_action("enter", &kb);
    // Pops: " " (whitespace submit) -> "" (before space) -> "important draft" (before Esc).
    assert!(ed4.undo());
    assert!(ed4.undo());
    assert!(ed4.undo());
    assert_eq!(ed4.text(), "important draft");

    // 5. Autocomplete respects rebound CursorUp / CursorDown / Interrupt and keeps Escape fallback.
    let mut custom_kb = Keybindings::default_bindings();
    custom_kb.set_bindings(TuiAction::CursorUp, vec!["ctrl+p".into()]);
    custom_kb.set_bindings(TuiAction::CursorDown, vec!["ctrl+n".into()]);
    custom_kb.set_bindings(TuiAction::Interrupt, vec!["ctrl+g".into()]);
    let mut ed5 = Editor::new();
    ed5.set_autocomplete(vec![
        crate::SelectItem::new("one", "one"),
        crate::SelectItem::new("two", "two"),
    ]);
    let _ = ed5.handle_editor_key_action("ctrl+n", &custom_kb);
    assert_eq!(
        ed5.autocomplete.as_ref().and_then(|ac| ac.selected_item()).map(|i| i.id.as_str()),
        Some("two")
    );
    let _ = ed5.handle_editor_key_action("ctrl+p", &custom_kb);
    assert_eq!(
        ed5.autocomplete.as_ref().and_then(|ac| ac.selected_item()).map(|i| i.id.as_str()),
        Some("one")
    );
    let _ = ed5.handle_editor_key_action("ctrl+g", &custom_kb);
    assert!(ed5.autocomplete.is_none());
    ed5.set_autocomplete(vec![crate::SelectItem::new("one", "one")]);
    let _ = ed5.handle_editor_key_action("escape", &custom_kb);
    assert!(ed5.autocomplete.is_none());
}

#[test]
fn prune_unused_pastes_retains_kill_ring_and_evicts_unreferenced() {
    let kb = Keybindings::default_bindings();
    let mut ed = Editor::new();
    let paste1 = (1..=12).map(|i| format!("keep{i}")).collect::<Vec<_>>().join("\n");
    let paste2 = (1..=12).map(|i| format!("drop{i}")).collect::<Vec<_>>().join("\n");

    // Kill paste1 into kill_ring so it lives only in kill_ring after undo eviction.
    ed.insert_text(&paste1);
    let _ = ed.handle_editor_key_action("ctrl+u", &kb);
    assert!(ed.is_empty());

    // Insert and discard paste2 without putting it in kill_ring.
    ed.insert_text(&paste2);
    ed.lines = vec![String::new()];
    ed.cursor_row = 0;
    ed.cursor_col = 0;

    // Push past MAX_UNDO_SNAPSHOTS to trigger prune_unused_pastes() and evict old snapshots.
    for i in 0..(MAX_UNDO_SNAPSHOTS + 5) {
        ed.insert_text(&format!("{i} "));
    }

    assert!(ed.pastes.contains_key(&1), "paste referenced by kill_ring must be retained");
    assert!(!ed.pastes.contains_key(&2), "unreferenced paste must be evicted");

    ed.clear_preserving_undo();
    assert!(ed.yank());
    assert_eq!(ed.text(), paste1);
}

#[test]
fn history_search_query_capped_at_max_bytes() {
    let kb = Keybindings::default_bindings();
    let mut ed = Editor::new();
    let _ = ed.handle_editor_key_action("ctrl+r", &kb);
    assert!(ed.in_history_search());
    for _ in 0..(HISTORY_SEARCH_MAX_BYTES + 20) {
        let _ = ed.handle_editor_key_action("a", &kb);
    }
    assert_eq!(
        ed.history_search.as_ref().map(|hs| hs.query.len()),
        Some(HISTORY_SEARCH_MAX_BYTES)
    );
    // Multibyte grapheme that would push past the byte cap is rejected without splitting UTF-8.
    let _ = ed.handle_editor_key_action("backspace", &kb);
    assert_eq!(
        ed.history_search.as_ref().map(|hs| hs.query.len()),
        Some(HISTORY_SEARCH_MAX_BYTES - 1)
    );
    let _ = ed.handle_editor_key_action("é", &kb);
    assert_eq!(
        ed.history_search.as_ref().map(|hs| hs.query.len()),
        Some(HISTORY_SEARCH_MAX_BYTES - 1)
    );
}
