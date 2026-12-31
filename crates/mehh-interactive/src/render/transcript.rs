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

fn emphasize_change(line: &str, other: &str, theme: &Theme) -> String {
    let (a, b) = (&line[1..], &other[1..]);
    let start: usize = a.chars().zip(b.chars()).take_while(|(x,y)| x==y).map(|(c,_)| c.len_utf8()).sum();
    let same: usize = a[start..].chars().rev().zip(b[start..].chars().rev())
        .take_while(|(x,y)| x==y).map(|(c,_)| c.len_utf8()).sum();
    let end = a.len() - same;
    format!("{}{}{}{}{}", &line[..1+start], theme.bold_open(), &a[start..end], theme.bold_close(), &a[end..])
}

fn render_tool_call_diff_lines(
    diff_str: &str,
    transcript_width: usize,
    theme: &Theme,
    item_lines: &mut Vec<String>,
    expanded: bool,
) {
    let clean_diff = mehh_tui::sanitize_terminal_text_cow(diff_str, true);
    let (visible, hidden) = if expanded { (clean_diff.lines().collect(), 0) } else { diff_visible_lines(&clean_diff) };
    let (added, removed) = diff_counts(&clean_diff);
    item_lines.extend(wrap_text_with_ansi(&format!("    {}  {}", theme.fg(&theme.tool_success, &format!("+{added}")),
        theme.fg(&theme.tool_error, &format!("−{removed}"))), transcript_width));
    let mut hunk = None;
    let diff_inner_w = transcript_width.saturating_sub(4).max(1);
    for (i, &line) in visible.iter().enumerate() {
        if line.starts_with("@@") {
            let mut parts = line.split_whitespace().skip(1);
            let mut number = || parts.next()?.get(1..)?.split(',').next()?.parse::<usize>().ok();
            hunk = number().zip(number());
        }
        let mut gutter = String::new();
        if let Some((old, new)) = &mut hunk {
            let minus = line.starts_with('-');
            if minus || line.starts_with(['+', ' ']) {
                if transcript_width >= 45 {
                    gutter = format!("{:>4}  ", if minus { *old } else { *new });
                }
                if !minus { *new = new.saturating_add(1); }
                if !line.starts_with('+') { *old = old.saturating_add(1); }
            }
        }
        let pair = if line.starts_with('-') { visible.get(i+1).filter(|s| s.starts_with('+')) }
            else if line.starts_with('+') { i.checked_sub(1).and_then(|n| visible.get(n)).filter(|s| s.starts_with('-')) }
            else { None };
        let body = match pair {
            Some(other) if hunk.is_some() => emphasize_change(line, other, theme),
            _ => line.to_owned(),
        };
        let line_expanded = expand_tabs_cow(&body);
        let (color, bg): (&str, &str) =
            if line_expanded.starts_with('+') && !line_expanded.starts_with("+++") {
                (theme.tool_success.as_str(), theme.diff_add_bg.as_str())
            } else if line_expanded.starts_with('-') && !line_expanded.starts_with("---") {
                (theme.tool_error.as_str(), theme.diff_del_bg.as_str())
            } else if line_expanded.starts_with("@@") {
                (theme.accent.as_str(), "")
            } else {
                (theme.dim.as_str(), "")
            };
        let colorized = format!("{color}{bg}{gutter}{line_expanded}");
        for wrapped in wrap_text_with_ansi(&colorized, diff_inner_w) {
            if bg.is_empty() {
                item_lines.push(format!("    {wrapped}{}", theme.reset()));
            } else {
                let body_w = mehh_tui::visible_width(&wrapped);
                let pad = transcript_width.saturating_sub(4 + body_w);
                let mut row = String::with_capacity(
                    4 + bg.len() * 2 + wrapped.len() + pad + 8,
                );
                row.push_str(bg);
                row.push_str("    ");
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
    for (item_idx, item) in state.items.iter().enumerate() {
        // Breathing room between turns; the transcript is a timeline, not a log dump.
        let tool = matches!(item, TranscriptItem::ToolCall { .. });
        let prev = tool && item_idx > 0 && matches!(state.items.get(item_idx - 1), Some(TranscriptItem::ToolCall { .. }));
        let next = tool && matches!(state.items.get(item_idx + 1), Some(TranscriptItem::ToolCall { .. }));
        // A new neighbour changes the branch glyph even for a cached row.
        let base_flags = base_flags | ((prev as u8) << 4) | ((next as u8) << 5)
            | (((tool && state.tools_expanded) as u8) << 6);
        if item_idx > 0 && !prev {
            segments.push(Arc::clone(&blank_sep));
            total_transcript_lines += 1;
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
                let clean_name = mehh_tui::sanitize_terminal_text_cow(name, false);
                let clean_status = mehh_tui::sanitize_terminal_text_cow(status, false);
                let clean_args = mehh_tui::sanitize_terminal_text_cow(args_summary, false);
                let sym = status_icon(status, *is_error, state.loader.frame, theme);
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
                        &format!("     ▸ {} lines · Alt+O to expand", output_preview.len())), transcript_width));
                }
                for line in output_preview.iter().filter(|_| !fold) {
                    let clean_line = mehh_tui::sanitize_terminal_text_cow(line, false);
                    let preview_line = format!("    {}", theme.fg(&theme.dim, &clean_line));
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
