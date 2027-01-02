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

pub(crate) fn is_undo_edit_tool(name: &str, args_summary: &str) -> bool {
    name == "undo_edit"
        || (name == "call_deferred_tool"
            && (args_summary == "undo_edit" || args_summary.starts_with("undo_edit ")))
}

struct DiffFileSection {
    old_path: Option<(String, String)>,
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
                old_path: None,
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
                    old_path: None,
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
                    old_path: None,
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
                sec.old_path = path.clone();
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
                old_path: None,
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
                old_path: None,
                path: None,
                add: 0,
                del: 0,
            });
            sec.add = sec.add.saturating_add(1);
        }
        if line.starts_with('-') && !line.starts_with("--- ") {
            let sec = cur.get_or_insert(DiffFileSection {
                old_path: None,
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

struct FileOp {
    item: usize,
    add: usize,
    del: usize,
}

struct ChangedEntry {
    key: String,
    base: String,
    extra_files: usize,
    order_item: usize,
    seq: usize,
    ops: Vec<FileOp>,
    reverted_item: Option<usize>,
}

pub(super) struct ChangedFileRow {
    pub(super) label: String,
    pub(super) add: usize,
    pub(super) del: usize,
    pub(super) item: usize,
    pub(super) reverted: bool,
}

pub(crate) struct ChangeSummary {
    pub(super) active_add: usize,
    pub(super) active_del: usize,
    pub(super) has_undo: bool,
    pub(super) files: Vec<ChangedFileRow>,
    pub(super) undone_items: std::collections::HashSet<usize>,
}

fn turn_scope_start(state: &InteractiveState) -> usize {
    if let Some(start) = state.turn_start_idx {
        return start.min(state.items.len());
    }
    state
        .items
        .iter()
        .rposition(|item| matches!(item, TranscriptItem::User(_)))
        .map_or(0, |idx| idx + 1)
}

fn analyze_changes(
    items: &[TranscriptItem],
    start: usize,
    cwd: Option<&std::path::Path>,
    max_files: usize,
) -> ChangeSummary {
    let mut idx_by_key: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut entries: Vec<ChangedEntry> = Vec::new();
    let mut active_ops_by_item: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    let mut undone_items: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut has_undo = false;
    let mut next_seq = 0usize;

    let entry_slot = |entries: &mut Vec<ChangedEntry>,
                      idx_by_key: &mut std::collections::HashMap<String, usize>,
                      next_seq: &mut usize,
                      key: String,
                      base: String,
                      order_item: usize|
     -> usize {
        if let Some(&pos) = idx_by_key.get(&key) {
            pos
        } else {
            let pos = entries.len();
            idx_by_key.insert(key.clone(), pos);
            let seq = *next_seq;
            *next_seq += 1;
            entries.push(ChangedEntry {
                key,
                base,
                extra_files: 0,
                order_item,
                seq,
                ops: Vec::new(),
                reverted_item: None,
            });
            pos
        }
    };

    let record_undo_key = |entries: &mut Vec<ChangedEntry>,
                           idx_by_key: &mut std::collections::HashMap<String, usize>,
                           active_ops_by_item: &mut std::collections::HashMap<usize, usize>,
                           undone_items: &mut std::collections::HashSet<usize>,
                           next_seq: &mut usize,
                           key: String,
                           base: String,
                           undo_idx: usize| {
        let pos = entry_slot(entries, idx_by_key, next_seq, key, base, undo_idx);
        let entry = &mut entries[pos];
        entry.order_item = undo_idx;
        if let Some(popped) = entry.ops.pop() {
            if let Some(cnt) = active_ops_by_item.get_mut(&popped.item) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    undone_items.insert(popped.item);
                }
            }
        }
        if entry.ops.is_empty() {
            entry.reverted_item = Some(undo_idx);
            entry.extra_files = 0;
        }
    };

    let record_forward_key = |entries: &mut Vec<ChangedEntry>,
                              idx_by_key: &mut std::collections::HashMap<String, usize>,
                              active_ops_by_item: &mut std::collections::HashMap<usize, usize>,
                              next_seq: &mut usize,
                              key: String,
                              base: String,
                              extra_files: usize,
                              item_idx: usize,
                              add: usize,
                              del: usize| {
        let pos = entry_slot(entries, idx_by_key, next_seq, key, base, item_idx);
        let entry = &mut entries[pos];
        entry.order_item = item_idx;
        entry.extra_files = extra_files;
        entry.reverted_item = None;
        entry.ops.push(FileOp {
            item: item_idx,
            add,
            del,
        });
        *active_ops_by_item.entry(item_idx).or_insert(0) += 1;
    };

    for (idx, item) in items.iter().enumerate().skip(start) {
        if !inspector::changed(item) {
            continue;
        }
        let TranscriptItem::ToolCall {
            name,
            args_summary,
            diff,
            ..
        } = item
        else {
            continue;
        };
        let diff_str = diff.as_deref().unwrap_or_default();
        let clean_diff = mehh_tui::sanitize_terminal_text_cow(diff_str, true);

        if is_undo_edit_tool(name, args_summary) {
            let mut summary = args_summary.trim();
            if name == "call_deferred_tool" {
                summary = summary
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, rest)| rest.trim());
            }
            if summary == "<invalid undo_edit args>" {
                continue;
            }
            has_undo = true;
            if summary.is_empty() || summary == "last_tx" || summary.starts_with("last_tx ") {
                let sections = split_diff_file_sections(&clean_diff, cwd);
                for sec in sections {
                    let chosen = match (&sec.path, &sec.old_path) {
                        (Some(p), Some(o)) if p.0 != o.0 => {
                            let o_has_ops = idx_by_key
                                .get(&o.0)
                                .is_some_and(|&pos| !entries[pos].ops.is_empty());
                            if o_has_ops {
                                Some(o.clone())
                            } else {
                                Some(p.clone())
                            }
                        }
                        (Some(p), _) => Some(p.clone()),
                        (None, Some(o)) => Some(o.clone()),
                        (None, None) => None,
                    };
                    if let Some((key, base)) = chosen {
                        record_undo_key(
                            &mut entries,
                            &mut idx_by_key,
                            &mut active_ops_by_item,
                            &mut undone_items,
                            &mut next_seq,
                            key,
                            base,
                            idx,
                        );
                    }
                }
            } else if let Some((key, base, _)) = normalize_changed_file(name, args_summary, cwd) {
                record_undo_key(
                    &mut entries,
                    &mut idx_by_key,
                    &mut active_ops_by_item,
                    &mut undone_items,
                    &mut next_seq,
                    key,
                    base,
                    idx,
                );
            }
            continue;
        }

        let Some((key, base, extra_files)) = normalize_changed_file(name, args_summary, cwd) else {
            continue;
        };
        if extra_files > 0 {
            let sections = split_diff_file_sections(&clean_diff, cwd);
            let headered = sections.iter().filter(|s| s.path.is_some()).count();
            if headered >= 2 {
                for sec in sections {
                    if let Some((sec_key, sec_base)) = sec.path {
                        record_forward_key(
                            &mut entries,
                            &mut idx_by_key,
                            &mut active_ops_by_item,
                            &mut next_seq,
                            sec_key,
                            sec_base,
                            0,
                            idx,
                            sec.add,
                            sec.del,
                        );
                    }
                }
                continue;
            }
        }
        let (add, del) = diff_counts(&clean_diff);
        record_forward_key(
            &mut entries,
            &mut idx_by_key,
            &mut active_ops_by_item,
            &mut next_seq,
            key,
            base,
            extra_files,
            idx,
            add,
            del,
        );
    }

    let mut active_add = 0usize;
    let mut active_del = 0usize;
    for entry in &entries {
        for op in &entry.ops {
            active_add = active_add.saturating_add(op.add);
            active_del = active_del.saturating_add(op.del);
        }
    }

    entries.sort_by(|a, b| b.order_item.cmp(&a.order_item).then_with(|| a.seq.cmp(&b.seq)));
    entries.truncate(max_files);

    let mut base_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for entry in &entries {
        *base_counts.entry(entry.base.clone()).or_insert(0) += 1;
    }
    let files = entries
        .into_iter()
        .map(|entry| {
            let label = if base_counts.get(entry.base.as_str()).copied().unwrap_or(0) > 1 {
                parent_and_file(&entry.key)
            } else {
                entry.base.as_str()
            };
            let mut clean = mehh_tui::sanitize_terminal_text_cow(label, false).into_owned();
            if entry.extra_files > 0 && !entry.ops.is_empty() {
                clean.push_str(&format!(" (+{})", entry.extra_files));
            }
            if let Some(last_active) = entry.ops.last() {
                let add = entry.ops.iter().fold(0usize, |acc, op| acc.saturating_add(op.add));
                let del = entry.ops.iter().fold(0usize, |acc, op| acc.saturating_add(op.del));
                ChangedFileRow {
                    label: clean,
                    add,
                    del,
                    item: last_active.item,
                    reverted: false,
                }
            } else {
                ChangedFileRow {
                    label: clean,
                    add: 0,
                    del: 0,
                    item: entry.reverted_item.unwrap_or(entry.order_item),
                    reverted: true,
                }
            }
        })
        .collect();

    ChangeSummary {
        active_add,
        active_del,
        has_undo,
        files,
        undone_items,
    }
}

fn change_ledger_key(
    state: &InteractiveState,
    cwd: Option<&std::path::Path>,
) -> crate::state::ChangeLedgerKey {
    crate::state::ChangeLedgerKey {
        transcript_len: state.items.len(),
        turn_start_idx: state.turn_start_idx,
        cwd: cwd.map(std::path::Path::to_path_buf),
        diff_revision: state.items.diff_revision(),
    }
}

pub(super) fn analyze_chat_changes_cached(
    state: &InteractiveState,
    cwd: Option<&std::path::Path>,
) -> Arc<ChangeSummary> {
    let key = change_ledger_key(state, cwd);
    {
        let cache = mehh_ai::lock_recover(&state.change_ledger_cache);
        if let Some(entry) = cache.chat.as_ref() {
            if entry.key == key {
                return Arc::clone(&entry.summary);
            }
        }
    }
    let summary = Arc::new(analyze_changes(&state.items, 0, cwd, 0));
    let mut cache = mehh_ai::lock_recover(&state.change_ledger_cache);
    cache.chat = Some(crate::state::CachedChangeLedger {
        key,
        summary: Arc::clone(&summary),
    });
    summary
}

pub(super) fn analyze_turn_changes_cached(
    state: &InteractiveState,
    cwd: Option<&std::path::Path>,
) -> Arc<ChangeSummary> {
    let key = change_ledger_key(state, cwd);
    {
        let cache = mehh_ai::lock_recover(&state.change_ledger_cache);
        if let Some(entry) = cache.turn.as_ref() {
            if entry.key == key {
                return Arc::clone(&entry.summary);
            }
        }
    }
    let summary = Arc::new(analyze_changes(&state.items, turn_scope_start(state), cwd, 5));
    let mut cache = mehh_ai::lock_recover(&state.change_ledger_cache);
    cache.turn = Some(crate::state::CachedChangeLedger {
        key,
        summary: Arc::clone(&summary),
    });
    summary
}

pub(crate) fn compute_turn_edits(
    state: &InteractiveState,
    cwd: Option<&std::path::Path>,
) -> (usize, usize) {
    let summary = analyze_turn_changes_cached(state, cwd);
    (summary.active_add, summary.active_del)
}

#[cfg(test)]
pub(crate) fn collect_changed_files(
    state: &InteractiveState,
    max_files: usize,
) -> Vec<(String, usize, usize)> {
    analyze_changes(&state.items, turn_scope_start(state), None, max_files)
        .files
        .into_iter()
        .map(|row| (row.label, row.add, row.del))
        .collect()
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

    // 4. CHANGED summarizes net active edits per path and marks reverted files clearly.
    let summary = analyze_turn_changes_cached(state, Some(&session.cwd));
    let (add_total, del_total) = if summary.has_undo {
        (summary.active_add, summary.active_del)
    } else {
        state.turn_edits
    };
    let mut changed_rows = Vec::new();
    if !summary.files.is_empty() || add_total + del_total > 0 {
        changed_rows.push(rail_divider(theme, bg));
        let summary_title = if summary.has_undo {
            if add_total + del_total > 0 {
                format!("CHANGED  +{add_total} −{del_total} (net)")
            } else if summary.files.iter().any(|f| !f.reverted) {
                "CHANGED".to_string()
            } else {
                "REVERTED".to_string()
            }
        } else if add_total + del_total > 0 {
            format!("CHANGED  +{add_total} −{del_total}")
        } else {
            "CHANGED".to_string()
        };
        changed_rows.push(rail_section_title(&summary_title, Some(("Files", &theme.accent, ClickAction::Inspect(InspectorTab::Files, None))), theme, bg));
        for file in &summary.files {
            let mut right = SpanLineBuilder::new();
            if file.reverted {
                right.push_styled(&theme.dim, "undone ");
            } else if file.add + file.del == 0 {
                right.push_styled(&theme.dim, "view › ");
            } else {
                right.push_styled(&theme.tool_success, &format!("+{}", file.add));
                right.push_plain(" ");
                right.push_styled(&theme.tool_error, &format!("−{} ", file.del));
            }
            let name_budget = RAIL_WIDTH.saturating_sub(1 + right.col);
            let mut left = SpanLineBuilder::new();
            left.push_plain(" ");
            left.push_styled(
                &theme.muted,
                &truncate_to_width(&file.label, name_budget, "…", false),
            );
            let built = left_right_rendered(left, right, RAIL_WIDTH);
            changed_rows.push(RenderedLine::plain(paint_rail_row(&built.text, RAIL_WIDTH, bg, reset))
                .with_action(0, RAIL_WIDTH, ClickAction::Inspect(InspectorTab::Diff, Some(file.item))));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_ledger_cache_reuses_and_invalidates_cleanly() {
        let mut state =
            InteractiveState::new(Vec::new(), &mehh_coding_agent::settings::Settings::default());
        let cwd = Path::new("/tmp/mehh-cache-a");
        let other_cwd = Path::new("/tmp/mehh-cache-b");

        state.push_item(TranscriptItem::User("edit a file".into()));
        state.push_item(TranscriptItem::ToolCall {
            id: "tc1".into(),
            name: "edit".into(),
            status: "completed".into(),
            is_error: false,
            args_summary: "src/lib.rs".into(),
            output_preview: Vec::new(),
            diff: Some("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n".into()),
            duration_ms: Some(12),
        });
        state.push_item(TranscriptItem::Assistant {
            thinking: String::new(),
            text: "hi".into(),
        });

        let turn1 = analyze_turn_changes_cached(&state, Some(cwd));
        let chat1 = analyze_chat_changes_cached(&state, Some(cwd));
        assert_eq!((turn1.active_add, turn1.active_del), (1, 1));

        // Streaming assistant text append must NOT invalidate the diff ledger cache.
        state.mutate_item_text_append(2, |item| {
            if let TranscriptItem::Assistant { text, .. } = item {
                text.push_str(" there");
                true
            } else {
                false
            }
        });
        let turn2 = analyze_turn_changes_cached(&state, Some(cwd));
        let chat2 = analyze_chat_changes_cached(&state, Some(cwd));
        assert!(Arc::ptr_eq(&turn1, &turn2));
        assert!(Arc::ptr_eq(&chat1, &chat2));

        // Changing cwd invalidates the cache.
        let turn_other_cwd = analyze_turn_changes_cached(&state, Some(other_cwd));
        assert!(!Arc::ptr_eq(&turn1, &turn_other_cwd));

        // Mutating a ToolCall diff invalidates and refreshes counts.
        let turn_before_mut = analyze_turn_changes_cached(&state, Some(cwd));
        if let Some(TranscriptItem::ToolCall { diff, .. }) = state.item_mut(1) {
            *diff = Some(
                "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1,2 @@\n-old\n+new1\n+new2\n".into(),
            );
        }
        let turn_after_mut = analyze_turn_changes_cached(&state, Some(cwd));
        assert!(!Arc::ptr_eq(&turn_before_mut, &turn_after_mut));
        assert_eq!((turn_after_mut.active_add, turn_after_mut.active_del), (2, 1));

        // Clearing items clears the cached ledger.
        state.clear_items();
        let turn_after_clear = analyze_turn_changes_cached(&state, Some(cwd));
        assert!(!Arc::ptr_eq(&turn_after_mut, &turn_after_clear));
        assert_eq!((turn_after_clear.active_add, turn_after_clear.active_del), (0, 0));
    }
}
