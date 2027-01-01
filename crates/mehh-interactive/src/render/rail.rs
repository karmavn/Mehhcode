//! Responsive Live Activity Side Rail shown on wide terminals (`>= 120` cols).
//! Strictly reads in-memory state/snapshots — zero blocking FS or git calls.

use super::*;
use crate::jobs::active_job_rows;

pub(crate) const RAIL_WIDTH: usize = 28;
pub(super) const RAIL_MIN_TERMINAL_WIDTH: usize = 120;

pub(super) fn is_rail_visible(
    state: &InteractiveState,
    editor: &Editor,
    session: &AgentSession,
    width: usize,
) -> bool {
    width >= RAIL_MIN_TERMINAL_WIDTH
        && state.side_rail_visible
        && (!state.items.is_empty() || state.is_busy)
        && editor.autocomplete.is_none()
        && (state.rail_pinned
            || width >= 140
            || state.turn_edits != (0, 0)
            || state
                .items
                .iter()
                .rev()
                .take_while(|i| !matches!(i, TranscriptItem::User(_)))
                .any(inspector::changed)
            || !active_job_rows(state, session).is_empty())
        && !(state.selector.is_some() || state.has_tool_approval())
}

fn paint_rail_row(line: &str, width: usize, bg: &str, reset: &str) -> String {
    if bg.is_empty() {
        let fitted = if mehh_tui::visible_width(line) > width {
            truncate_to_width(line, width, "…", false)
        } else {
            line.to_string()
        };
        let pad = width.saturating_sub(mehh_tui::visible_width(&fitted));
        let mut out = fitted;
        if pad > 0 {
            out.extend(std::iter::repeat_n(' ', pad));
        }
        return out;
    }
    paint_surface_row(line, width, bg, reset)
}

fn rail_line(text: String, width: usize, bg: &str, reset: &str) -> RenderedLine {
    let fitted = if mehh_tui::visible_width(&text) > width {
        truncate_to_width(&text, width, "…", false)
    } else {
        text
    };
    RenderedLine::plain(paint_rail_row(&fitted, width, bg, reset))
}

fn rail_section_title(
    title: &str,
    right_label: Option<(&str, &str, ClickAction)>,
    theme: &Theme,
    bg: &str,
) -> RenderedLine {
    let mut right = SpanLineBuilder::new();
    if let Some((label, color, action)) = right_label {
        right.push_clickable(color, label, action);
        right.push_plain(" ");
    }
    let title_budget = RAIL_WIDTH.saturating_sub(1 + right.col);
    let mut left = SpanLineBuilder::new();
    left.push_plain(" ");
    left.push_styled(&theme.dim, &truncate_to_width(title, title_budget, "…", false));
    let built = left_right_rendered(left, right, RAIL_WIDTH);
    RenderedLine {
        text: paint_rail_row(&built.text, RAIL_WIDTH, bg, theme.reset()),
        regions: built.regions,
    }
}

fn rail_divider(theme: &Theme, bg: &str) -> RenderedLine {
    let rule = format!(" {} ", horizontal_rule(RAIL_WIDTH.saturating_sub(2)));
    let col = if !theme.border.is_empty() {
        theme.border.as_str()
    } else {
        theme.border_muted.as_str()
    };
    rail_line(theme.fg(col, &rule), RAIL_WIDTH, bg, theme.reset())
}

fn normalize_rel_path(raw: &str, cwd: Option<&std::path::Path>) -> (String, String) {
    let mut norm = raw.trim().replace('\\', "/");
    if let Some(cwd_path) = cwd {
        let cwd_norm = cwd_path.to_string_lossy().replace('\\', "/");
        let cwd_s = cwd_norm.trim_end_matches('/');
        if !cwd_s.is_empty() && norm.len() > cwd_s.len() {
            let matches_prefix = if cfg!(windows) {
                norm.get(..cwd_s.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(cwd_s))
            } else {
                norm.starts_with(cwd_s)
            };
            if matches_prefix && norm.as_bytes().get(cwd_s.len()) == Some(&b'/') {
                norm = norm[cwd_s.len() + 1..].to_string();
            }
        }
    }
    while let Some(stripped) = norm.strip_prefix("./") {
        norm = stripped.to_string();
    }
    let base = norm
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(&norm)
        .to_string();
    (norm, base)
}

fn parent_and_file(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    let Some(slash) = trimmed.rfind('/') else {
        return trimmed;
    };
    match trimmed[..slash].rfind('/') {
        Some(prev) => &trimmed[prev + 1..],
        None => trimmed,
    }
}

fn normalize_changed_file(
    tool_name: &str,
    args_summary: &str,
    cwd: Option<&std::path::Path>,
) -> Option<(String, String, usize)> {
    let mut tool = tool_name;
    let mut summary = args_summary.trim();
    if tool == "call_deferred_tool" {
        let (inner_name, rest) = summary.split_once(char::is_whitespace)?;
        tool = inner_name;
        summary = rest.trim();
    }
    if summary.is_empty() {
        return (tool != "undo_edit").then(|| ("edit".to_string(), "edit".to_string(), 0));
    }
    if summary == "<invalid patch>"
        || summary == "<invalid undo_edit args>"
        || summary == "last_tx"
        || summary.starts_with("last_tx ")
    {
        return None;
    }
    let mut extra_files = 0usize;
    if let Some(idx) = summary.rfind(" (+") {
        if let Some(digits) = summary[idx + 3..].strip_suffix(" more)") {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                extra_files = digits.parse::<usize>().unwrap_or(0);
                summary = summary[..idx].trim();
            }
        }
    }
    if let Some((_, dst)) = summary.rsplit_once(" -> ") {
        let dst = dst.trim();
        if !dst.is_empty() {
            summary = dst;
        }
    }
    let (norm, display) = normalize_rel_path(summary, cwd);
    if norm.is_empty() {
        return (tool != "undo_edit").then(|| ("edit".to_string(), "edit".to_string(), 0));
    }
    Some((norm, display, extra_files))
}

struct DiffFileSection {
    path: Option<(String, String)>,
    add: usize,
    del: usize,
}

fn split_diff_file_sections(
    clean_diff: &str,
    cwd: Option<&std::path::Path>,
) -> Vec<DiffFileSection> {
    let mut sections: Vec<DiffFileSection> = Vec::new();
    let mut cur: Option<DiffFileSection> = None;
    let mut hunk: Option<(usize, usize)> = None;
    let mut pending_old: Option<String> = None;
    let mut pending_git = false;

    for line in clean_diff.lines() {
        if line.starts_with("diff --git ") {
            if let Some(sec) = cur.take() {
                sections.push(sec);
            }
            hunk = None;
            pending_old = None;
            pending_git = true;
            cur = Some(DiffFileSection {
                path: None,
                add: 0,
                del: 0,
            });
            continue;
        }
        if line.starts_with("@@") {
            hunk = parse_diff_hunk_header(line).map(|(_, old_rem, _, new_rem)| (old_rem, new_rem));
            pending_old = None;
            continue;
        }
        if let Some((old_rem, new_rem)) = &mut hunk {
            if *old_rem > 0 || *new_rem > 0 {
                let sec = cur.get_or_insert(DiffFileSection {
                    path: None,
                    add: 0,
                    del: 0,
                });
                if line.starts_with('+') {
                    sec.add = sec.add.saturating_add(1);
                    *new_rem = new_rem.saturating_sub(1);
                } else if line.starts_with('-') {
                    sec.del = sec.del.saturating_add(1);
                    *old_rem = old_rem.saturating_sub(1);
                } else if line.starts_with(' ') {
                    *old_rem = old_rem.saturating_sub(1);
                    *new_rem = new_rem.saturating_sub(1);
                }
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            hunk = None;
            let raw = rest.split('\t').next().unwrap_or(rest).trim();
            if !(pending_git
                && cur
                    .as_ref()
                    .is_some_and(|s| s.path.is_none() && s.add == 0 && s.del == 0))
            {
                if let Some(sec) = cur.take() {
                    sections.push(sec);
                }
                pending_git = false;
                cur = Some(DiffFileSection {
                    path: None,
                    add: 0,
                    del: 0,
                });
            }
            let path = if !raw.is_empty() && raw != "/dev/null" {
                let stripped = if pending_git {
                    raw.strip_prefix("a/").unwrap_or(raw)
                } else {
                    raw
                };
                let norm = normalize_rel_path(stripped, cwd);
                (!norm.0.is_empty()).then_some(norm)
            } else {
                None
            };
            if let Some(sec) = cur.as_mut() {
                sec.path = path;
            }
            pending_old = Some(raw.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            hunk = None;
            let new_raw = rest.split('\t').next().unwrap_or(rest).trim();
            let old_raw = pending_old.take();
            let sec = cur.get_or_insert(DiffFileSection {
                path: None,
                add: 0,
                del: 0,
            });
            if !new_raw.is_empty() && new_raw != "/dev/null" {
                let git_pair = old_raw
                    .as_deref()
                    .and_then(|o| o.strip_prefix("a/"))
                    .zip(new_raw.strip_prefix("b/"))
                    .is_some_and(|(o, n)| o == n);
                let stripped = if pending_git || git_pair {
                    new_raw.strip_prefix("b/").unwrap_or(new_raw)
                } else {
                    new_raw
                };
                let norm = normalize_rel_path(stripped, cwd);
                if !norm.0.is_empty() {
                    sec.path = Some(norm);
                }
            }
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++ ") {
            let sec = cur.get_or_insert(DiffFileSection {
                path: None,
                add: 0,
                del: 0,
            });
            sec.add = sec.add.saturating_add(1);
        }
        if line.starts_with('-') && !line.starts_with("--- ") {
            let sec = cur.get_or_insert(DiffFileSection {
                path: None,
                add: 0,
                del: 0,
            });
            sec.del = sec.del.saturating_add(1);
        }
    }
    if let Some(sec) = cur {
        sections.push(sec);
    }
    sections
}

struct ChangedEntry {
    item: usize,
    key: String,
    base: String,
    extra_files: usize,
    add: usize,
    del: usize,
}

fn push_changed_entry(
    entries: &mut Vec<ChangedEntry>,
    idx_by_key: &mut std::collections::HashMap<String, usize>,
    max_files: usize,
    entry: ChangedEntry,
) {
    if let Some(&pos) = idx_by_key.get(&entry.key) {
        entries[pos].add = entries[pos].add.saturating_add(entry.add);
        entries[pos].del = entries[pos].del.saturating_add(entry.del);
    } else if entries.len() < max_files {
        let pos = entries.len();
        idx_by_key.insert(entry.key.clone(), pos);
        entries.push(entry);
    }
}

fn collect_changed_files_in(
    state: &InteractiveState,
    cwd: Option<&std::path::Path>,
    max_files: usize,
) -> Vec<(String, usize, usize, usize)> {
    let mut idx_by_key: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut entries: Vec<ChangedEntry> = Vec::new();
    let start = state.turn_start_idx.unwrap_or(0).min(state.items.len());
    for (idx, item) in state.items.iter().enumerate().skip(start).rev() {
        if state.turn_start_idx.is_none() && matches!(item, TranscriptItem::User(_)) {
            break;
        }
        let TranscriptItem::ToolCall {
            name,
            args_summary,
            is_error: false,
            diff,
            ..
        } = item
        else {
            continue;
        };
        if !inspector::changed(item) {
            continue;
        }
        let diff_str = diff.as_deref().unwrap_or_default();
        let Some((key, base, extra_files)) = normalize_changed_file(name, args_summary, cwd) else {
            continue;
        };
        if extra_files == 0 && !idx_by_key.contains_key(&key) && entries.len() >= max_files {
            continue;
        }
        if extra_files > 0
            && !diff_str.contains("--- ")
            && !idx_by_key.contains_key(&key)
            && entries.len() >= max_files
        {
            continue;
        }
        let clean_diff = mehh_tui::sanitize_terminal_text_cow(diff_str, true);
        if extra_files > 0 {
            let sections = split_diff_file_sections(&clean_diff, cwd);
            let headered = sections.iter().filter(|s| s.path.is_some()).count();
            if headered >= 2 {
                for sec in sections {
                    if let Some((sec_key, sec_base)) = sec.path {
                        push_changed_entry(
                            &mut entries,
                            &mut idx_by_key,
                            max_files,
                            ChangedEntry {
                                item: idx,
                                key: sec_key,
                                base: sec_base,
                                extra_files: 0,
                                add: sec.add,
                                del: sec.del,
                            },
                        );
                    }
                }
                continue;
            }
        }
        let (add, del) = diff_counts(&clean_diff);
        push_changed_entry(
            &mut entries,
            &mut idx_by_key,
            max_files,
            ChangedEntry {
                item: idx,
                key,
                base,
                extra_files,
                add,
                del,
            },
        );
    }

    let mut base_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for entry in &entries {
        *base_counts.entry(entry.base.clone()).or_insert(0) += 1;
    }
    entries
        .into_iter()
        .map(|entry| {
            let label = if base_counts.get(entry.base.as_str()).copied().unwrap_or(0) > 1 {
                parent_and_file(&entry.key)
            } else {
                entry.base.as_str()
            };
            let mut clean = mehh_tui::sanitize_terminal_text_cow(label, false).into_owned();
            if entry.extra_files > 0 {
                clean.push_str(&format!(" (+{})", entry.extra_files));
            }
            (clean, entry.add, entry.del, entry.item)
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn collect_changed_files(
    state: &InteractiveState,
    max_files: usize,
) -> Vec<(String, usize, usize)> {
    collect_changed_files_in(state, None, max_files).into_iter().map(|(name, a, d, _)| (name, a, d)).collect()
}

pub(crate) fn render_side_rail(
    state: &InteractiveState,
    session: &AgentSession,
    content_height: usize,
    metrics: &ContextMetrics,
) -> Vec<RenderedLine> {
    let theme = &state.theme;
    let bg = surface_bg(theme);
    let reset = theme.reset();

    // 1. SESSION (always shown)
    let workflow = format!("{:?}", session.workflow()).to_ascii_lowercase();
    let mut session_rows = Vec::new();
    session_rows.push(rail_section_title("SESSION", Some(("Info", &theme.accent, ClickAction::Inspect(InspectorTab::Info, None))), theme, bg));
    session_rows.push(rail_line(
        theme.fg(&theme.text, &format!(" {}", mehh_tui::sanitize_terminal_text(&compact_path(&session.cwd, 26), false))),
        RAIL_WIDTH, bg, reset,
    ));
    let mut meta_parts = vec![theme.fg(&theme.accent, &workflow)];
    if let Some(branch) = &state.branch_label {
        let clean_branch = mehh_tui::sanitize_terminal_text_cow(branch, false);
        let branch_budget = RAIL_WIDTH.saturating_sub(1 + mehh_tui::visible_width(&workflow) + 3);
        if branch_budget >= 4 {
            meta_parts.push(theme.fg(
                &theme.muted,
                &truncate_to_width(&format!("git {clean_branch}"), branch_budget, "…", false),
            ));
        }
    }
    session_rows.push(rail_line(
        format!(" {}", meta_parts.join(&theme.fg(&theme.dim, " · "))),
        RAIL_WIDTH,
        bg,
        reset,
    ));
    if let Some((sb_label, sb_color)) = sandbox_badge(session, theme) {
        let mut sb = SpanLineBuilder::new();
        sb.push_plain(" ");
        sb.push_clickable(
            sb_color,
            &truncate_to_width(sb_label, RAIL_WIDTH.saturating_sub(1), "…", false),
            ClickAction::OpenSandboxStatus,
        );
        let built = sb.finish(RAIL_WIDTH);
        session_rows.push(RenderedLine {
            text: paint_rail_row(&built.text, RAIL_WIDTH, bg, reset),
            regions: built.regions,
        });
    }

    // 2. CONTEXT (always shown)
    let ctx_color = if metrics.ctx_pct >= 85 {
        &theme.error
    } else if metrics.ctx_pct >= 70 {
        &theme.warning
    } else {
        &theme.accent
    };
    let mut context_rows = Vec::new();
    context_rows.push(rail_divider(theme, bg));
    context_rows.push(rail_section_title("CONTEXT", None, theme, bg));
    context_rows.push(rail_line(
        format!(
            " {} / {} tokens",
            theme.fg(ctx_color, &compact_count(metrics.ctx_tokens)),
            compact_count(session.active_context_window())
        ),
        RAIL_WIDTH,
        bg,
        reset,
    ));
    let io_text = if state.total_cache_read_tokens > 0 && state.total_input_tokens > 0 {
        let hit_pct =
            (state.total_cache_read_tokens as f64 / state.total_input_tokens as f64) * 100.0;
        let candidate = format!(
            " {} in / {} out · {hit_pct:.0}% cache",
            compact_count(state.total_input_tokens),
            compact_count(state.total_output_tokens)
        );
        if mehh_tui::visible_width(&candidate) <= RAIL_WIDTH {
            candidate
        } else {
            format!(
                " {}/{} · {hit_pct:.0}% cache",
                compact_count(state.total_input_tokens),
                compact_count(state.total_output_tokens)
            )
        }
    } else {
        format!(
            " {} in / {} out",
            compact_count(state.total_input_tokens),
            compact_count(state.total_output_tokens)
        )
    };
    context_rows.push(rail_line(
        theme.fg(&theme.muted, &io_text),
        RAIL_WIDTH,
        bg,
        reset,
    ));
    let mut cost_right = SpanLineBuilder::new();
    if let Some(tps) = metrics.turn_tps {
        cost_right.push_styled(&theme.dim, &format!("{tps:.1} t/s "));
    }
    let cost_budget = RAIL_WIDTH.saturating_sub(1 + cost_right.col);
    let mut cost_line = SpanLineBuilder::new();
    cost_line.push_plain(" ");
    cost_line.push_styled(
        &theme.success,
        &truncate_to_width(&metrics.cost_label, cost_budget, "…", false),
    );
    let cost_built = left_right_rendered(cost_line, cost_right, RAIL_WIDTH);
    context_rows.push(RenderedLine {
        text: paint_rail_row(&cost_built.text, RAIL_WIDTH, bg, reset),
        regions: cost_built.regions,
    });

    // 3. ACTIVITY (from canonical jobs::active_job_rows; omitted if tight)
    let active = active_job_rows(state, session);
    let mut activity_rows = Vec::new();
    activity_rows.push(rail_divider(theme, bg));
    activity_rows.push(rail_section_title(
        "ACTIVITY",
        Some(("Alt+J", &theme.accent, ClickAction::OpenJobs)),
        theme,
        bg,
    ));
    let idle = active.is_empty();
    if idle {
        activity_rows.push(rail_line(
            format!(" {}", theme.fg(&theme.accent, "Agents  ›")),
            RAIL_WIDTH,
            bg,
            reset,
        ).with_action(0, RAIL_WIDTH, ClickAction::Inspect(InspectorTab::Agents, None)));
    } else {
        for job in active.iter().take(4) {
            let icon = status_icon(&job.status, false, state.loader.frame, theme);
            let title = job
                .label
                .split(" · ")
                .next()
                .unwrap_or(&job.label);
            let clean_title = mehh_tui::sanitize_terminal_text_cow(title, false);
            let secs = format!("{}s", job.elapsed_ms / 1000);
            let mut right = SpanLineBuilder::new();
            right.push_styled(&theme.dim, &format!("{secs} "));
            let mut left = SpanLineBuilder::new();
            left.push_plain(" ");
            left.push_prestyled(&icon);
            left.push_plain(" ");
            let title_budget = RAIL_WIDTH.saturating_sub(left.col + right.col);
            left.push_clickable(
                &theme.text,
                &truncate_to_width(&clean_title, title_budget, "…", false),
                ClickAction::JobDetail(job.key.id.clone()),
            );
            let built = left_right_rendered(left, right, RAIL_WIDTH);
            activity_rows.push(RenderedLine {
                text: paint_rail_row(&built.text, RAIL_WIDTH, bg, reset),
                regions: built.regions,
            });
        }
        if active.len() > 4 {
            let more_label = format!("+{} more (/jobs)", active.len() - 4);
            let mut more = SpanLineBuilder::new();
            more.push_plain(" ");
            more.push_clickable(
                &theme.accent,
                &truncate_to_width(&more_label, RAIL_WIDTH.saturating_sub(1), "…", false),
                ClickAction::OpenJobs,
            );
            let built = more.finish(RAIL_WIDTH);
            activity_rows.push(RenderedLine {
                text: paint_rail_row(&built.text, RAIL_WIDTH, bg, reset),
                regions: built.regions,
            });
        }
    }

    // 4. CHANGED links to the most recent recorded operation on each path.
    let files = collect_changed_files_in(state, Some(&session.cwd), 5);
    let (add_total, del_total) = state.turn_edits;
    let mut changed_rows = Vec::new();
    if !files.is_empty() || add_total + del_total > 0 {
        changed_rows.push(rail_divider(theme, bg));
        let summary_title = if add_total + del_total > 0 {
            format!("CHANGED  +{add_total} −{del_total}")
        } else {
            "CHANGED".to_string()
        };
        changed_rows.push(rail_section_title(&summary_title, Some(("Files", &theme.accent, ClickAction::Inspect(InspectorTab::Files, None))), theme, bg));
        for (name, add, del, idx) in files {
            let mut right = SpanLineBuilder::new();
            if add + del == 0 {
                right.push_styled(&theme.dim, "view › ");
            } else {
                right.push_styled(&theme.tool_success, &format!("+{add}"));
                right.push_plain(" ");
                right.push_styled(&theme.tool_error, &format!("−{del} "));
            }
            let name_budget = RAIL_WIDTH.saturating_sub(1 + right.col);
            let mut left = SpanLineBuilder::new();
            left.push_plain(" ");
            left.push_styled(
                &theme.muted,
                &truncate_to_width(&name, name_budget, "…", false),
            );
            let built = left_right_rendered(left, right, RAIL_WIDTH);
            changed_rows.push(RenderedLine::plain(paint_rail_row(&built.text, RAIL_WIDTH, bg, reset))
                .with_action(0, RAIL_WIDTH, ClickAction::Inspect(InspectorTab::Diff, Some(idx))));
        }
    }

    let mut rows = Vec::with_capacity(content_height);
    // When space is tight, actual work wins over idle controls and usage.
    let sections = if !changed_rows.is_empty() &&
        content_height < session_rows.len() + context_rows.len() + activity_rows.len() + changed_rows.len() {
        if idle {
            [session_rows, changed_rows, context_rows, activity_rows]
        } else {
            [session_rows, activity_rows, changed_rows, context_rows]
        }
    } else {
        [session_rows, context_rows, activity_rows, changed_rows]
    };
    for (idx, section) in sections
        .into_iter()
        .enumerate()
    {
        let remaining = content_height.saturating_sub(rows.len());
        if section.len() <= remaining {
            rows.extend(section);
        } else if idx > 0 && remaining >= 2 {
            // Keep the section title and at least one row.
            if remaining >= 3 {
                rows.extend(section.into_iter().take(remaining));
            } else {
                rows.extend(section.into_iter().skip(1).take(remaining));
            }
            break;
        } else if rows.is_empty() {
            rows.extend(section.into_iter().take(content_height));
            break;
        } else {
            break;
        }
    }
    let blank = if bg.is_empty() {
        " ".repeat(RAIL_WIDTH)
    } else {
        paint_surface_row("", RAIL_WIDTH, bg, reset)
    };
    while rows.len() < content_height {
        rows.push(RenderedLine::plain(blank.clone()));
    }
    rows.truncate(content_height);
    rows
}
