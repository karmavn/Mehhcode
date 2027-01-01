use super::*;

fn push_entry_segments(
    entry: &super::state::CachedTranscriptEntry,
    blank_sep: &Arc<[String]>,
    segments: &mut Vec<Arc<[String]>>,
) -> usize {
    let mut count = 0usize;
    if !entry.lines.is_empty() {
        count += entry.lines.len();
        segments.push(Arc::clone(&entry.lines));
        return count;
    }
    if !entry.thinking_lines.is_empty() {
        count += entry.thinking_lines.len();
        segments.push(Arc::clone(&entry.thinking_lines));
    }
    if !entry.text_prefix_lines.is_empty() {
        count += entry.text_prefix_lines.len();
        segments.push(Arc::clone(&entry.text_prefix_lines));
    }
    if entry.text_needs_sep {
        count += 1;
        segments.push(Arc::clone(blank_sep));
    }
    if !entry.text_tail_lines.is_empty() {
        count += entry.text_tail_lines.len();
        segments.push(Arc::clone(&entry.text_tail_lines));
    }
    count
}

fn grapheme_bounds(s: &str) -> Vec<usize> {
    let mut tmp = s.to_string();
    let mut bounds = Vec::with_capacity(s.len().min(256) + 1);
    bounds.push(tmp.len());
    while mehh_tui::pop_last_grapheme(&mut tmp) {
        bounds.push(tmp.len());
    }
    bounds.reverse();
    bounds
}

pub(crate) fn emphasize_change(
    line: &str,
    other: &str,
    theme: &Theme,
    hi_bg: &str,
    line_bg: &str,
) -> String {
    let (a, b) = (&line[1..], &other[1..]);
    let (start, end) = if a.is_ascii() && b.is_ascii() {
        let ab = a.as_bytes();
        let bb = b.as_bytes();
        let start = ab.iter().zip(bb.iter()).take_while(|(x, y)| x == y).count();
        let same = ab[start..]
            .iter()
            .rev()
            .zip(bb[start..].iter().rev())
            .take_while(|(x, y)| x == y)
            .count();
        (start, ab.len() - same)
    } else if a.len() <= 8192 && b.len() <= 8192 {
        let ab = grapheme_bounds(a);
        let bb = grapheme_bounds(b);
        let ag = ab.len() - 1;
        let bg = bb.len() - 1;
        let mut prefix = 0usize;
        while prefix < ag
            && prefix < bg
            && a[ab[prefix]..ab[prefix + 1]] == b[bb[prefix]..bb[prefix + 1]]
        {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < ag - prefix
            && suffix < bg - prefix
            && a[ab[ag - 1 - suffix]..ab[ag - suffix]]
                == b[bb[bg - 1 - suffix]..bb[bg - suffix]]
        {
            suffix += 1;
        }
        (ab[prefix], ab[ag - suffix])
    } else {
        return line.to_string();
    };
    if start == end {
        return line.to_string();
    }
    // Never emit `\x1b[0m` here: restore row `line_bg` (or `\x1b[49m` when the row has no tint)
    // so the foreground survives and custom `hi_bg` never bleeds to the end of the line.
    if hi_bg.is_empty() {
        format!(
            "{}{}{}{}{}",
            &line[..1 + start],
            theme.bold_open(),
            &a[start..end],
            theme.bold_close(),
            &a[end..]
        )
    } else {
        let restore_bg = if line_bg.is_empty() {
            "\x1b[49m"
        } else {
            line_bg
        };
        format!(
            "{}{}{}{}{}{}{}",
            &line[..1 + start],
            hi_bg,
            theme.bold_open(),
            &a[start..end],
            theme.bold_close(),
            restore_bg,
            &a[end..]
        )
    }
}

pub(crate) fn render_tool_call_diff_lines(
    diff_str: &str,
    transcript_width: usize,
    theme: &Theme,
    item_lines: &mut Vec<String>,
    expanded: bool,
) {
    let clean_diff = mehh_tui::sanitize_terminal_text_cow(diff_str, true);
    // A single-file replacement already has a path in the tool row. Keep
    // rename and multi-file headers; Alt+O and the reader retain raw headers.
    let mut header_check = clean_diff.lines();
    let compact_header = !expanded
        && matches!(
            (header_check.next(), header_check.next(), header_check.next()),
            (Some(a), Some(b), Some(c))
                if a.starts_with("--- ")
                    && b.starts_with("+++ ")
                    && a[4..] == b[4..]
                    && c.starts_with("@@")
        )
        && !header_check.any(|l| l.starts_with("--- "));
    let (visible, hidden) = if expanded {
        (clean_diff.lines().collect(), 0)
    } else if compact_header {
        let mut iter = clean_diff.lines().skip(2);
        let vis: Vec<&str> = iter.by_ref().take(24).collect();
        (vis, iter.count())
    } else {
        diff_visible_lines(&clean_diff)
    };
    let (added, removed) = diff_counts(&clean_diff);
    item_lines.extend(wrap_text_with_ansi(
        &format!(
            "    {}  {}  {}",
            theme.fg(&theme.dim, "⎿"),
            theme.fg(&theme.tool_success, &format!("+{added}")),
            theme.fg(&theme.tool_error, &format!("−{removed}"))
        ),
        transcript_width,
    ));
    let mut max_line_no = 0usize;
    for &line in &visible {
        if let Some((old_start, old_count, new_start, new_count)) = parse_diff_hunk_header(line) {
            max_line_no = max_line_no
                .max(old_start.saturating_add(old_count.saturating_sub(1)))
                .max(new_start.saturating_add(new_count.saturating_sub(1)));
        }
    }
    let num_w = if max_line_no == 0 {
        3
    } else {
        (max_line_no.ilog10() as usize + 1).max(3)
    };
    let mut hunk: Option<(usize, usize, usize, usize)> = None;
    let mut prev_hunk_del: Option<&str> = None;
    let diff_inner_w = transcript_width.saturating_sub(4).max(1);
    for (i, &line) in visible.iter().enumerate() {
        if line.starts_with("diff --git ") {
            hunk = None;
        } else if line.starts_with("@@") {
            hunk = parse_diff_hunk_header(line);
        }
        let in_active_hunk =
            matches!(hunk, Some((_, old_rem, _, new_rem)) if old_rem > 0 || new_rem > 0);
        if !in_active_hunk && (line.starts_with("--- ") || line.starts_with("+++ ")) {
            hunk = None;
        }
        let is_add = if in_active_hunk {
            line.starts_with('+')
        } else {
            line.starts_with('+') && !line.starts_with("+++ ")
        };
        let is_del = if in_active_hunk {
            line.starts_with('-')
        } else {
            line.starts_with('-') && !line.starts_with("--- ")
        };
        let is_ctx = line.starts_with(' ');
        let mut gutter = String::new();
        let mut next_can_be_hunk_add = false;
        if let Some((old, old_rem, new, new_rem)) = &mut hunk {
            if in_active_hunk && (is_add || is_del || is_ctx) {
                if transcript_width >= 60 {
                    gutter = if is_del {
                        format!("{:>num_w$} {:num_w$} │ ", *old, "")
                    } else if is_add {
                        format!("{:num_w$} {:>num_w$} │ ", "", *new)
                    } else {
                        format!("{:>num_w$} {:>num_w$} │ ", *old, *new)
                    };
                } else if transcript_width >= 45 {
                    gutter = format!(
                        "{:>w$}  ",
                        if is_del { *old } else { *new },
                        w = num_w.max(4)
                    );
                }
                if !is_del {
                    *new = new.saturating_add(1);
                    *new_rem = new_rem.saturating_sub(1);
                }
                if !is_add {
                    *old = old.saturating_add(1);
                    *old_rem = old_rem.saturating_sub(1);
                }
                next_can_be_hunk_add = *new_rem > 0;
            }
        }
        let (color, bg, hi_bg): (&str, &str, &str) = if is_add {
            (
                theme.tool_success.as_str(),
                theme.diff_add_bg.as_str(),
                theme.diff_add_hi_bg.as_str(),
            )
        } else if is_del {
            (
                theme.tool_error.as_str(),
                theme.diff_del_bg.as_str(),
                theme.diff_del_hi_bg.as_str(),
            )
        } else if line.starts_with("@@") {
            (theme.accent.as_str(), "", "")
        } else {
            (theme.dim.as_str(), "", "")
        };
        let pair = if is_del && next_can_be_hunk_add {
            visible.get(i + 1).copied().filter(|s| s.starts_with('+'))
        } else if is_add && in_active_hunk {
            prev_hunk_del
        } else {
            None
        };
        prev_hunk_del = if in_active_hunk && is_del {
            Some(line)
        } else {
            None
        };
        let body = match pair {
            Some(other) => emphasize_change(line, other, theme, hi_bg, bg),
            None => line.to_owned(),
        };
        let line_expanded = expand_tabs_cow(&body);
        let gutter_w = if gutter.is_empty() {
            0
        } else {
            mehh_tui::visible_width(&gutter)
        };
        let indent_w = if gutter_w > 0 && diff_inner_w > gutter_w + 8 {
            gutter_w
        } else {
            0
        };
        let wrapped_lines = if indent_w > 0 {
            wrap_text_with_ansi(&format!("{color}{bg}{line_expanded}"), diff_inner_w - indent_w)
        } else {
            wrap_text_with_ansi(&format!("{color}{bg}{gutter}{line_expanded}"), diff_inner_w)
        };
        let cont_pad = if indent_w > 0 {
            " ".repeat(indent_w)
        } else {
            String::new()
        };
        for (wi, wrapped) in wrapped_lines.into_iter().enumerate() {
            let prefix = if indent_w == 0 {
                ""
            } else if wi == 0 {
                gutter.as_str()
            } else {
                cont_pad.as_str()
            };
            if bg.is_empty() {
                if prefix.is_empty() {
                    item_lines.push(format!("    {wrapped}{}", theme.reset()));
                } else {
                    item_lines.push(format!("    {color}{prefix}{wrapped}{}", theme.reset()));
                }
            } else {
                let body_w = mehh_tui::visible_width(prefix) + mehh_tui::visible_width(&wrapped);
                let pad = transcript_width.saturating_sub(4 + body_w);
                let mut row = String::with_capacity(
                    4 + bg.len() * 2 + color.len() + prefix.len() + wrapped.len() + pad + 8,
                );
                row.push_str(bg);
                row.push_str("    ");
                if !prefix.is_empty() {
                    row.push_str(color);
                    row.push_str(prefix);
                }
                row.push_str(&wrapped);
                if pad > 0 {
                    row.push_str(bg);
                    row.extend(std::iter::repeat_n(' ', pad));
                }
                row.push_str(theme.reset());
                item_lines.push(row);
            }
        }
    }
    if hidden > 0 {
        item_lines.push(format!(
            "    {}",
            theme.fg(&theme.dim, &format!("… (+{hidden} more lines) · Alt+O"))
        ));
    }
}

pub(super) fn render_transcript_segments(
    state: &InteractiveState,
    transcript_width: usize,
    hide_thinking: bool,
) -> (Vec<Arc<[String]>>, usize) {
    let theme = &state.theme;
    // 4. Transcript — store cached Arc<[String]> segments and materialize only
    //    visible viewport lines so off-screen history does not clone strings every tick.
    let mut segments: Vec<Arc<[String]>> = Vec::with_capacity(state.items.len().saturating_mul(2));
    let mut total_transcript_lines = 0usize;
    let blank_sep: Arc<[String]> = Arc::from([String::new()]);
    let thinking_elapsed_map = mehh_ai::lock_recover(&state.thinking_elapsed);
    let turn_started = *mehh_ai::lock_recover(&state.turn_started_at);
    let turn_completed = *mehh_ai::lock_recover(&state.turn_completed_at);
    let live_elapsed_ms = match (turn_started, turn_completed) {
        (Some(s), None) => Some(s.elapsed().as_millis() as u64),
        (Some(s), Some(c)) => Some(c.saturating_duration_since(s).as_millis() as u64),
        (None, _) => None,
    };
    let mut cache = mehh_ai::lock_recover(&state.transcript_cache);
    if cache.len() > state.items.len() {
        cache.truncate(state.items.len());
    } else if cache.len() < state.items.len() {
        cache.resize_with(state.items.len(), || None);
    }
    let theme_name_hash = hash_theme_name(&theme.name);
    let is_animating_status = |s: &str, err: bool| !err && !is_terminal_tool_status(s);
    let last_user_idx = state
        .items
        .iter()
        .rposition(|i| matches!(i, TranscriptItem::User(_)));
    let last_assistant_idx = state
        .items
        .iter()
        .rposition(|i| matches!(i, TranscriptItem::Assistant { .. }))
        .filter(|&a_idx| last_user_idx.is_none_or(|u_idx| a_idx > u_idx));

    let base_flags = (hide_thinking as u8) | ((state.thinking_expanded as u8) << 1);
    // Only collapse adjacent successful exploration. Failures, edits and active
    // calls stay visible. Leave individual cached rows intact for Alt+O.
    let mut grouped_until = 0;
    let pending = state.pending_approval.as_ref().filter(|p| !p.reply_tx.is_closed());
    let waiting_idx = pending.and_then(|p| state.items.iter().rposition(|item| {
        matches!(item, TranscriptItem::ToolCall { name, status, .. }
            if name == &p.tool_name && status == "running")
    }));
    let exploration = |item: &TranscriptItem| matches!(item, TranscriptItem::ToolCall {
        name, status, is_error: false, diff: None, ..
    } if status == "completed" && matches!(name.as_str(), "read" | "grep" | "find" | "ls"));
    for (item_idx, item) in state.items.iter().enumerate() {
        if item_idx < grouped_until { continue; }
        // Breathing room between turns; the transcript is a timeline, not a log dump.
        let tool = matches!(item, TranscriptItem::ToolCall { .. });
        let prev = tool && item_idx > 0 && matches!(state.items.get(item_idx - 1), Some(TranscriptItem::ToolCall { .. }));
        let next = tool && matches!(state.items.get(item_idx + 1), Some(TranscriptItem::ToolCall { .. }));
        // A new neighbour changes the branch glyph even for a cached row.
        let waiting = Some(item_idx) == waiting_idx;
        let base_flags = base_flags | ((waiting as u8) << 7) | ((prev as u8) << 4) | ((next as u8) << 5)
            | (((tool && state.tools_expanded) as u8) << 6);
        if item_idx > 0 && !prev {
            segments.push(Arc::clone(&blank_sep));
            total_transcript_lines += 1;
        }
        if !state.tools_expanded && exploration(item) {
            let group = state.items.iter().skip(item_idx).take_while(|i| exploration(i));
            let mut reads = 0;
            let mut searches = 0;
            for entry in group {
                if matches!(entry, TranscriptItem::ToolCall { name, .. } if name == "read") {
                    reads += 1;
                } else {
                    searches += 1;
                }
            }
            grouped_until = item_idx + reads + searches;
            if reads + searches >= 3 {
                let mut counts = Vec::new();
                if reads > 0 {
                    counts.push(format!("{reads} read{}", if reads == 1 { "" } else { "s" }));
                }
                if searches > 0 {
                    counts.push(format!("{searches} search{}", if searches == 1 { "" } else { "es" }));
                }
                let branch = if grouped_until < state.items.len() && matches!(state.items[grouped_until], TranscriptItem::ToolCall { .. }) {
                    "├─ "
                } else if prev { "└─ " } else { "" };
                let line = format!("  {}{} {}  {}", theme.fg(&theme.dim, branch), theme.fg(&theme.success, "✓"),
                    counts.join(" · "), theme.fg(&theme.dim, "Alt+O expand"));
                segments.push(Arc::from([truncate_to_width(&line, transcript_width, "…", false)]));
                total_transcript_lines += 1;
                continue;
            }
            grouped_until = item_idx + 1;
        }
        let is_current_item = state.is_busy && item_idx + 1 == state.items.len();
        let item_rev = state.items.revision_of(item_idx);
        // Unchanged history without animation or thinking timestamps has
        // no per-frame inputs. Avoid looking those up for every old turn.
        if !is_current_item && item_rev.is_some() {
            if let Some(entry) = &cache[item_idx] {
                if entry.static_layout && entry.item_rev == item_rev
                    && entry.flags == base_flags && entry.width == transcript_width
                    && entry.theme_name_hash == theme_name_hash
                    && entry.theme_generation == state.theme_generation
                {
                    total_transcript_lines += push_entry_segments(entry, &blank_sep, &mut segments);
                    continue;
                }
            }
        }
        let allow_live_elapsed = Some(item_idx) == last_assistant_idx;
        let thinking_elapsed_opt = thinking_elapsed_map.get(&item_idx).copied();
        let is_thinking_active = matches!(
            item,
            TranscriptItem::Assistant { text, .. }
            if is_current_item && text.is_empty() && thinking_elapsed_opt.is_none()
        );
        let needs_frame = match item {
            TranscriptItem::Assistant { thinking, .. } => {
                is_thinking_active && !thinking.is_empty() && !hide_thinking && !state.thinking_expanded
            }
            TranscriptItem::ToolCall {
                status, is_error, ..
            } => is_animating_status(status, *is_error),
            TranscriptItem::Subagent {
                status,
                is_error,
                children,
                ..
            } => {
                is_animating_status(status, *is_error)
                    || children
                        .iter()
                        .any(|r| is_animating_status(&r.status, false))
            }
            _ => false,
        };
        let shows_collapsed_elapsed = matches!(
            item,
            TranscriptItem::Assistant { thinking, .. }
            if !thinking.is_empty() && !hide_thinking && !state.thinking_expanded && !is_thinking_active
        );
        let raw_elapsed_ms = if shows_collapsed_elapsed {
            thinking_elapsed_opt
                .or_else(|| allow_live_elapsed.then_some(live_elapsed_ms).flatten())
        } else {
            None
        };
        let effective_elapsed_tenths = raw_elapsed_ms
            .map_or(0, |ms| ((ms as f64 / 1000.0) * 10.0).round() as u64);
        let flags = base_flags
            | ((is_thinking_active as u8) << 2)
            | ((is_current_item as u8) << 3);
        let frame_key = if needs_frame { state.loader.frame } else { 0 };
        if let Some(rev) = item_rev {
            if let Some(ref entry) = cache[item_idx] {
                if entry.width == transcript_width
                    && entry.flags == flags
                    && entry.frame == frame_key
                    && entry.thinking_elapsed == effective_elapsed_tenths
                    && entry.theme_name_hash == theme_name_hash
                    && entry.theme_generation == state.theme_generation
                    && entry.item_rev == Some(rev)
                {
                    total_transcript_lines += push_entry_segments(entry, &blank_sep, &mut segments);
                    continue;
                }
            }
        }
        let skip_text_hash = is_current_item
            && item_rev.is_some()
            && cache[item_idx].as_ref().is_none_or(|e| e.item_rev != item_rev);
        let (pre_thinking_hash, pre_text_hash, item_hash) = match item {
            TranscriptItem::Assistant { thinking, text } => {
                let th = if thinking.is_empty() {
                    [0u8; 16]
                } else {
                    hash_str_128(thinking)
                };
                if text.is_empty() {
                    let tx = [0u8; 16];
                    (th, Some(tx), Some(hash_assistant_item_from_parts(&th, &tx)))
                } else if skip_text_hash {
                    (th, None, None)
                } else {
                    let tx = hash_str_128(text);
                    (th, Some(tx), Some(hash_assistant_item_from_parts(&th, &tx)))
                }
            }
            _ => ([0u8; 16], None, Some(hash_transcript_item(item))),
        };
        if let Some(ref entry) = cache[item_idx] {
            if entry.width == transcript_width
                && entry.flags == flags
                && entry.frame == frame_key
                && entry.thinking_elapsed == effective_elapsed_tenths
                && entry.theme_name_hash == theme_name_hash
                && entry.theme_generation == state.theme_generation
                && matches!((entry.item_hash, item_hash), (Some(a), Some(b)) if a == b)
            {
                total_transcript_lines += push_entry_segments(entry, &blank_sep, &mut segments);
                continue;
            }
        }
        let mut thinking_hash = [0u8; 16];
        let mut thinking_lines: Arc<[String]> = Arc::from([]);
        let mut text_hash: Option<[u8; 16]> = None;
        let mut text_prefix_lines: Arc<[String]> = Arc::from([]);
        let mut text_needs_sep = false;
        let mut text_tail_lines: Arc<[String]> = Arc::from([]);
        let mut streaming_md: Option<super::state::StreamingMarkdownPrefix> = None;
        let mut item_lines = Vec::new();
        match item {
            TranscriptItem::User(text) => {
                item_lines.extend(render_user_turn(text, transcript_width, theme));
            }
            TranscriptItem::Assistant { thinking, text } => {
                let prev_entry = cache[item_idx].as_ref();
                if !thinking.is_empty() && !hide_thinking {
                    thinking_hash = pre_thinking_hash;
                    let reuse_thinking = prev_entry.is_some_and(|prev| {
                        prev.width == transcript_width
                            && prev.flags == flags
                            && prev.frame == frame_key
                            && prev.thinking_elapsed == effective_elapsed_tenths
                            && prev.theme_name_hash == theme_name_hash
                            && prev.theme_generation == state.theme_generation
                            && prev.thinking_hash == thinking_hash
                    });
                    if reuse_thinking {
                        if let Some(prev) = prev_entry {
                            thinking_lines = Arc::clone(&prev.thinking_lines);
                        }
                    } else {
                        let clean_thinking = mehh_tui::sanitize_terminal_text_cow(thinking, true);
                        let preview = thinking_preview_frame(
                            &clean_thinking,
                            state.thinking_expanded,
                            is_thinking_active,
                            raw_elapsed_ms,
                            state.loader.frame,
                        );
                        let formatted = theme.fg(&theme.thinking_text, &preview);
                        let rendered_thinking = wrap_text_with_ansi(&formatted, transcript_width);
                        thinking_lines = Arc::from(rendered_thinking);
                    }
                }
                if !text.is_empty() {
                    text_hash = pre_text_hash;
                    let reuse_text = prev_entry.is_some_and(|prev| {
                        prev.width == transcript_width
                            && prev.theme_name_hash == theme_name_hash
                            && prev.theme_generation == state.theme_generation
                            && (matches!(
                                (prev.text_hash, text_hash),
                                (Some(a), Some(b)) if a == b
                            ) || (prev.item_rev.is_some() && prev.item_rev == item_rev))
                    });
                    if reuse_text {
                        if let Some(prev) = prev_entry {
                            text_prefix_lines = Arc::clone(&prev.text_prefix_lines);
                            text_needs_sep = prev.text_needs_sep;
                            text_tail_lines = Arc::clone(&prev.text_tail_lines);
                            streaming_md = prev.streaming_md.clone();
                        }
                    } else {
                        let clean_text = mehh_tui::sanitize_terminal_text_cow(text, true);
                        let trusted_append_only = item_rev.is_some_and(|rev| {
                            state.streaming_append_only == Some((item_idx, rev))
                        });
                        let (pfx, sep, tail, md_cache) = render_markdown_incremental_parts(
                            clean_text,
                            theme,
                            transcript_width,
                            prev_entry.and_then(|prev| prev.streaming_md.as_ref()),
                            state.theme_generation,
                            trusted_append_only,
                        );
                        text_prefix_lines = pfx;
                        text_needs_sep = sep;
                        text_tail_lines = tail;
                        streaming_md = md_cache;
                    }
                }
            }
            TranscriptItem::ToolCall {
                id: _id,
                name,
                status,
                is_error,
                args_summary,
                output_preview,
                diff,
                duration_ms,
            } => {
                let status = if waiting { "awaiting approval" } else { status.as_str() };
                let clean_name = mehh_tui::sanitize_terminal_text_cow(name, false);
                let clean_status = mehh_tui::sanitize_terminal_text_cow(status, false);
                let clean_args = mehh_tui::sanitize_terminal_text_cow(args_summary, false);
                let sym = if waiting { theme.fg(&theme.warning, "◌") }
                    else { status_icon(status, *is_error, state.loader.frame, theme) };
                let summary_part = if !clean_args.is_empty() {
                    format!(" {}", theme.fg(&theme.accent, &clean_args))
                } else {
                    String::new()
                };
                let status_part = if status == "completed" {
                    String::new()
                } else {
                    format!(" {}", theme.fg(&theme.dim, &clean_status))
                };
                let duration_part = tool_duration_label(*duration_ms);
                let branch = if next { "├─ " } else if prev { "└─ " } else { "" };
                let formatted = format!(
                    "  {}{sym} {}{summary_part}{status_part}{duration_part}",
                    theme.fg(&theme.dim, branch),
                    theme.fg(&theme.text, &clean_name)
                );
                item_lines.extend(wrap_text_with_ansi(&formatted, transcript_width));

                let fold = !state.tools_expanded && !is_error && status == "completed" && output_preview.len() > 2;
                if fold {
                    item_lines.extend(wrap_text_with_ansi(&theme.fg(&theme.dim,
                        &format!("    ⎿  ▸ {} lines · Alt+O to expand", output_preview.len())), transcript_width));
                }
                for (pi, line) in output_preview.iter().filter(|_| !fold).enumerate() {
                    let clean_line = mehh_tui::sanitize_terminal_text_cow(line, false);
                    let lead = if pi == 0 { "    ⎿  " } else { "       " };
                    let preview_line = format!("{}{}", theme.fg(&theme.dim, lead), theme.fg(&theme.dim, &clean_line));
                    item_lines.extend(wrap_text_with_ansi(&preview_line, transcript_width));
                }

                if let Some(diff_str) = diff {
                    render_tool_call_diff_lines(diff_str, transcript_width, theme, &mut item_lines, state.tools_expanded);
                }
            }
            TranscriptItem::Subagent {
                id: _id,
                mode,
                status,
                is_error,
                children,
            } => {
                let clean_mode = mehh_tui::sanitize_terminal_text_cow(mode, false);
                let clean_status = mehh_tui::sanitize_terminal_text_cow(status, false);
                let sym = status_icon(status, *is_error, state.loader.frame, theme);
                let formatted = format!(
                    "  {sym} subagent {} {}",
                    theme.fg(&theme.accent, &clean_mode),
                    theme.fg(&theme.dim, &clean_status)
                );
                item_lines.extend(wrap_text_with_ansi(&formatted, transcript_width));

                for row in children {
                    let clean_label = mehh_tui::sanitize_terminal_text_cow(&row.label, false);
                    let clean_row_status =
                        mehh_tui::sanitize_terminal_text_cow(&row.status, false);
                    let clean_detail = mehh_tui::sanitize_terminal_text_cow(&row.detail, false);
                    let row_sym =
                        status_icon(&row.status, false, state.loader.frame, theme);
                    let mut row_line =
                        format!("    {row_sym} {}", theme.fg(&theme.text, &clean_label));
                    if row.label != row.status && !clean_row_status.is_empty() {
                        row_line.push_str(&format!(": {}", theme.fg(&theme.dim, &clean_row_status)));
                    }
                    // A finished tool row has detail == status ("completed");
                    // omit the redundant suffix instead of printing it twice.
                    if !clean_detail.is_empty() && row.detail != row.status {
                        row_line.push_str(&format!(" {}", theme.fg(&theme.dim, &clean_detail)));
                    }
                    item_lines.extend(wrap_text_with_ansi(&row_line, transcript_width));
                }
            }
            TranscriptItem::System(text) => {
                let severity = classify_system_severity(text);
                let color = match severity {
                    SystemSeverity::Error => &theme.error,
                    SystemSeverity::Warning => &theme.warning,
                    SystemSeverity::Success => &theme.success,
                    SystemSeverity::Info => &theme.dim,
                };
                let enriched = if severity == SystemSeverity::Error {
                    enrich_system_recovery_hint(text)
                } else {
                    std::borrow::Cow::Borrowed(text.as_str())
                };
                let clean_text = mehh_tui::sanitize_terminal_text_cow(&enriched, true);
                for sub in clean_text.split('\n') {
                    let formatted = theme.fg(color, &format!("• {sub}"));
                    item_lines.extend(wrap_text_with_ansi(&formatted, transcript_width));
                }
            }
        }
        let entry = super::state::CachedTranscriptEntry {
            static_layout: !needs_frame && !matches!(item,
                TranscriptItem::Assistant { thinking, .. } if !thinking.is_empty()),
            width: transcript_width,
            flags,
            frame: frame_key,
            thinking_elapsed: effective_elapsed_tenths,
            theme_name_hash,
            theme_generation: state.theme_generation,
            item_rev,
            item_hash,
            thinking_hash,
            thinking_lines,
            text_hash,
            text_prefix_lines,
            text_needs_sep,
            text_tail_lines,
            streaming_md,
            lines: Arc::from(item_lines),
        };
        total_transcript_lines += push_entry_segments(&entry, &blank_sep, &mut segments);
        cache[item_idx] = Some(entry);
    }

    (segments, total_transcript_lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_header_does_not_steal_visible_diff_lines() {
        let mut lines = vec![
            "--- src/lib.rs".to_string(),
            "+++ src/lib.rs".to_string(),
            "@@ -1,24 +1,24 @@".to_string(),
        ];
        for i in 1..=25 {
            lines.push(format!("+line {i}"));
        }
        let diff = lines.join("\n");
        let theme = Theme::dark().with_color_profile(mehh_tui::ColorProfile::None);
        let mut out = Vec::new();
        render_tool_call_diff_lines(&diff, 80, &theme, &mut out, false);
        let plain = out.join("\n");
        // Header + 24 visible diff lines (hunk + 23 body lines) + 1 hidden-summary line = 26 rows.
        assert!(plain.contains("line 23"), "expected 24th non-header line:\n{plain}");
        assert!(plain.contains("(+2 more lines)"), "expected 2 hidden lines:\n{plain}");
        assert!(!plain.contains("--- src/lib.rs"), "compact header should stay hidden:\n{plain}");
    }
}
