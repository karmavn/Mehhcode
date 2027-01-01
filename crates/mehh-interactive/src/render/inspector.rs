//! Read-only review of the current transcript. No Git, file or provider I/O.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTab {
    Agents,
    Files,
    Diff,
    Info,
}

use InspectorTab::*;
const TABS: [(InspectorTab, &str); 4] = [
    (Agents, "Agents"),
    (Files, "Files"),
    (Diff, "Diff"),
    (Info, "Info"),
];

const MAX_INSPECTOR_DIFF_BYTES: usize = 32 * 1024;
const MAX_INSPECTOR_DIFF_LINES: usize = 400;
const MAX_INSPECTOR_WRITE_BYTES: usize = 16 * 1024;
const MAX_INSPECTOR_WRITE_LINES: usize = 200;

#[derive(Clone, PartialEq, Eq)]
enum AgentEntry {
    Subagent(String),
    Shell(String),
}

struct CachedPatch {
    item_idx: usize,
    revision: u64,
    theme_generation: u64,
    width: usize,
    redact_secrets: bool,
    has_diff: bool,
    session_leaf: Option<String>,
    lines: Vec<String>,
}

#[derive(Default)]
pub(crate) struct Inspector {
    patch: Mutex<Option<CachedPatch>>,
    pub(crate) tab: Option<InspectorTab>,
    selected: Option<usize>,
    // Resolve keyboard actions against the rows the user actually saw.
    agent_ids: Mutex<Vec<AgentEntry>>,
    agent: Option<AgentEntry>,
    pub(super) agent_detail: bool,
    offset: usize,
    max_offset: AtomicUsize,
    size: i8,
}

pub(super) fn changed(item: &TranscriptItem) -> bool {
    matches!(item, TranscriptItem::ToolCall { name, args_summary, status, is_error: false, diff, .. }
        if status == "completed" && (diff.is_some() || name == "write" ||
            rail::is_undo_edit_tool(name, args_summary) ||
            (name == "call_deferred_tool" && args_summary.starts_with("write "))))
}

fn changes(items: &[TranscriptItem]) -> impl DoubleEndedIterator<Item = usize> + '_ {
    items
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(i, item)| changed(item).then_some(i))
}

impl Inspector {
    pub(crate) fn open(&mut self, tab: InspectorTab, item: Option<usize>) {
        self.agent_detail = false;
        if tab != Agents {
            mehh_ai::lock_recover(&self.agent_ids).clear();
        }
        self.tab = Some(tab);
        self.selected = item;
        self.offset = 0;
    }

    pub(crate) fn close(&mut self) {
        *mehh_ai::lock_recover(&self.patch) = None;
        mehh_ai::lock_recover(&self.agent_ids).clear();
        self.agent = None;
        self.agent_detail = false;
        self.tab = None;
        self.selected = None;
        self.offset = 0;
    }

    pub(crate) fn open_agent(&mut self, id: String) {
        self.open(Agents, self.selected);
        self.agent = Some(AgentEntry::Subagent(id));
        self.agent_detail = true;
    }

    fn selected(&self, items: &[TranscriptItem]) -> Option<usize> {
        self.selected
            .filter(|&i| items.get(i).is_some_and(changed))
            .or_else(|| changes(items).next())
    }

    pub(crate) fn handle_key(&mut self, key: &str, items: &[TranscriptItem]) {
        let Some(tab) = self.tab else { return };
        let max = self.max_offset.load(Ordering::Relaxed);
        self.offset = self.offset.min(max);
        if tab == Agents && !self.agent_detail {
            let ids = mehh_ai::lock_recover(&self.agent_ids);
            if !ids.is_empty() {
                let pos = ids
                    .iter()
                    .position(|id| Some(id) == self.agent.as_ref())
                    .unwrap_or(0);
                let next = match key {
                    "down" | "j" => Some(pos + 1),
                    "up" | "k" => Some(pos.saturating_sub(1)),
                    "home" => Some(0),
                    "end" => Some(ids.len() - 1),
                    "pageup" => Some(pos.saturating_sub(4)),
                    "pagedown" => Some(pos + 4),
                    "enter" => {
                        self.agent_detail = true;
                        Some(pos)
                    }
                    _ => None,
                };
                if let Some(next) = next {
                    self.agent = Some(ids[next.min(ids.len() - 1)].clone());
                    self.offset = 0;
                    return;
                }
            }
        }
        match key {
            "escape" | "enter" if self.agent_detail => self.open(Agents, self.selected),
            "escape" | "ctrl+c" | "q" => self.close(),
            "tab" | "right" | "backtab" | "left" => {
                let pos = TABS.iter().position(|&(t, _)| t == tab).unwrap_or_default();
                let step = if matches!(key, "left" | "backtab") {
                    3
                } else {
                    1
                };
                self.open(TABS[(pos + step) % TABS.len()].0, self.selected);
            }
            "enter" if tab == Files => self.open(Diff, self.selected(items)),
            "enter" if tab == Diff => self.open(Files, self.selected(items)),
            "+" | "=" => self.size = (self.size + 1).min(3),
            "-" => self.size = (self.size - 1).max(-3),
            "up" | "down" | "k" | "j" if tab == Files => {
                self.move_change(items, matches!(key, "down" | "j"));
            }
            "[" | "]" if tab == Diff => self.move_change(items, key == "]"),
            "home" if tab == Files => self.selected = changes(items).next(),
            "end" if tab == Files => self.selected = changes(items).next_back(),
            "up" | "k" => self.offset = self.offset.saturating_sub(1),
            "down" | "j" => self.offset = (self.offset + 1).min(max),
            "pageup" => self.offset = self.offset.saturating_sub(8),
            "pagedown" => self.offset = (self.offset + 8).min(max),
            "home" => self.offset = 0,
            "end" => self.offset = max,
            _ => {}
        }
    }

    fn move_change(&mut self, items: &[TranscriptItem], older: bool) {
        if let Some(i) = self.selected(items) {
            let next = if older {
                changes(items).find(|&n| n < i)
            } else {
                changes(items).rev().find(|&n| n > i)
            };
            self.selected = Some(next.unwrap_or(i));
            self.offset = 0;
        }
    }
}

fn bound_preview_slice(text: &str, max_bytes: usize, max_lines: usize) -> (&str, bool) {
    let byte_end = text.floor_char_boundary(text.len().min(max_bytes));
    let mut truncated = byte_end < text.len();
    let slice = &text[..byte_end];
    let mut lines = 0usize;
    let mut end = slice.len();
    for (idx, b) in slice.bytes().enumerate() {
        if b == b'\n' {
            lines += 1;
            if lines == max_lines {
                if idx + 1 < slice.len() {
                    end = if idx > 0 && slice.as_bytes()[idx - 1] == b'\r' {
                        idx - 1
                    } else {
                        idx
                    };
                    truncated = true;
                }
                break;
            }
        }
    }
    (&slice[..end], truncated)
}

fn redact_if_needed<'a>(text: &'a str, redact: bool) -> std::borrow::Cow<'a, str> {
    if redact {
        std::borrow::Cow::Owned(mehh_sandbox::redact_secrets(text).0)
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

fn written_text<'a>(session: &'a AgentSession, id: &str) -> Option<&'a str> {
    session
        .session()
        .active_path_entries()
        .into_iter()
        .rev()
        .find_map(|entry| {
            let SessionEntryKind::Message {
                message: Message::Assistant(answer),
            } = &entry.kind
            else {
                return None;
            };
            answer.content.iter().find_map(|block| {
                let AssistantContentBlock::ToolCall(call) = block else {
                    return None;
                };
                if call.id != id {
                    return None;
                }
                if call.name == "write" {
                    call.arguments.get("content")?.as_str()
                } else if call.name == "call_deferred_tool"
                    && call
                        .arguments
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        == Some("write")
                {
                    call.arguments
                        .get("arguments")?
                        .as_object()?
                        .get("content")?
                        .as_str()
                } else {
                    None
                }
            })
        })
}

fn body(
    state: &InteractiveState,
    session: &AgentSession,
    tab: InspectorTab,
    width: usize,
    height: usize,
) -> Vec<RenderedLine> {
    let t = &state.theme;
    let panel = &state.inspector;
    let mut rows = Vec::new();
    let clean = |s: &str| mehh_tui::sanitize_terminal_text(s, false);
    let label = |color: &str, s: &str| RenderedLine::plain(t.fg(color, &format!(" {}", clean(s))));
    let mut offset = panel.offset;
    match tab {
        Agents => {
            let jobs = crate::jobs::active_job_rows(state, session);
            let live = |id: &str| {
                jobs.iter()
                    .find(|j| j.key.id.strip_prefix("agent/") == Some(id))
            };
            if panel.agent_detail {
                let Some(entry) = panel.agent.as_ref() else {
                    panel.max_offset.store(0, Ordering::Relaxed);
                    return rows;
                };
                match entry {
                    AgentEntry::Subagent(id) => {
                        let job = live(id);
                        let child =
                            crate::jobs::child_rows(&state.items).find(|(_, c)| &c.child_id == id);
                        let status = job
                            .map(|j| j.status.as_str())
                            .or_else(|| child.map(|(_, c)| c.status.as_str()))
                            .unwrap_or("unavailable");
                        let mode = child.map_or("Agent", |(mode, _)| mode);
                        rows.push(label(&t.accent, &format!("{mode} · {status}")));
                        let mut wrap = |color: &str, text: &str| {
                            rows.extend(
                                wrap_text_with_ansi(&format!(" {}", clean(text)), width)
                                    .into_iter()
                                    .map(|s| RenderedLine::plain(t.fg(color, &s))),
                            );
                        };
                        wrap(&t.dim, id);
                        if let Some(job) = job {
                            wrap(
                                &t.muted,
                                &format!("{}s · {}", job.elapsed_ms / 1000, job.label),
                            );
                        }
                        if let Some((_, c)) = child {
                            if !c.task.is_empty() {
                                wrap(&t.text, &c.task);
                            }
                            if (c.status == "blocked" || c.status == "failed")
                                && !c.detail.is_empty()
                            {
                                wrap(&t.warning, &c.detail);
                            }
                            if !c.tools.is_empty() {
                                wrap(&t.accent, "Recent tools · newest first");
                                for tool in &c.tools {
                                    let color = match tool.status.as_str() {
                                        "running" => &t.accent,
                                        "completed" => &t.tool_success,
                                        _ => &t.tool_error,
                                    };
                                    wrap(color, &format!("{} · {}", tool.status, tool.summary));
                                }
                            } else if !c.detail.is_empty()
                                && c.detail != c.status
                                && c.status == "running"
                            {
                                wrap(&t.muted, &c.detail);
                            } else if c.status != "blocked" || c.detail.is_empty() {
                                let msg = if job.is_none()
                                    && c.task.is_empty()
                                    && c.detail.is_empty()
                                {
                                    "Detailed activity log is not restored after resuming this session."
                                } else {
                                    "No tool activity recorded."
                                };
                                wrap(&t.dim, msg);
                            }
                        } else {
                            wrap(
                                &t.dim,
                                if job.is_some() {
                                    "Waiting for activity…"
                                } else {
                                    "No activity recorded."
                                },
                            );
                        }
                    }
                    AgentEntry::Shell(id) => {
                        let job = jobs.iter().find(|j| &j.key.id == id);
                        let status = job.map(|j| j.status.as_str()).unwrap_or("unavailable");
                        rows.push(label(&t.accent, &format!("Shell · {status}")));
                        let mut wrap = |color: &str, text: &str| {
                            rows.extend(
                                wrap_text_with_ansi(&format!(" {}", clean(text)), width)
                                    .into_iter()
                                    .map(|s| RenderedLine::plain(t.fg(color, &s))),
                            );
                        };
                        wrap(&t.dim, id);
                        if let Some(job) = job {
                            wrap(
                                &t.muted,
                                &format!("{}s · {}", job.elapsed_ms / 1000, job.label),
                            );
                        }
                        if let Some(tail) = id
                            .strip_prefix("shell/")
                            .and_then(|s| s.parse::<u64>().ok())
                            .and_then(|n| session.shell_jobs().tail(n))
                        {
                            let redact_secrets = session
                                .try_sandbox_config()
                                .is_none_or(|cfg| cfg.redact_secrets);
                            let (bounded, truncated) = bound_preview_slice(
                                &tail,
                                MAX_INSPECTOR_WRITE_BYTES,
                                MAX_INSPECTOR_WRITE_LINES,
                            );
                            let redacted = redact_if_needed(bounded, redact_secrets);
                            let safe = mehh_tui::sanitize_terminal_text_cow(&redacted, true);
                            let mut iter = safe.lines().peekable();
                            for line in iter.by_ref().take(MAX_INSPECTOR_WRITE_LINES) {
                                let expanded = expand_tabs_cow(line);
                                rows.extend(
                                    wrap_text_with_ansi(&format!(" │ {expanded}"), width)
                                        .into_iter()
                                        .map(RenderedLine::plain),
                                );
                            }
                            if truncated || iter.peek().is_some() {
                                rows.push(label(&t.dim, "… partial output"));
                            }
                        } else if job.is_some() {
                            wrap(&t.dim, "Waiting for output…");
                        } else {
                            wrap(&t.dim, "Shell job is no longer available.");
                        }
                    }
                }
            } else {
                rows.push(
                    label(&t.accent, &format!("Live jobs · {}", jobs.len())).with_action(
                        0,
                        width,
                        ClickAction::OpenJobs,
                    ),
                );
                // Keep the same selection when a live job finishes and leaves the registry.
                let mut children = std::collections::HashMap::new();
                let mut ids = mehh_ai::lock_recover(&panel.agent_ids);
                ids.clear();
                ids.extend(jobs.iter().filter_map(|j| {
                    j.key
                        .id
                        .strip_prefix("agent/")
                        .map(|id| AgentEntry::Subagent(id.to_owned()))
                }));
                for (mode, child) in crate::jobs::child_rows(&state.items) {
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        children.entry(&child.child_id)
                    {
                        slot.insert((mode, child));
                        if live(&child.child_id).is_none() {
                            ids.push(AgentEntry::Subagent(child.child_id.clone()));
                        }
                    }
                }
                let has_subagents = !ids.is_empty();
                ids.extend(
                    jobs.iter()
                        .filter(|j| j.key.id.starts_with("shell/"))
                        .map(|j| AgentEntry::Shell(j.key.id.clone())),
                );
                let selected = panel
                    .agent
                    .as_ref()
                    .filter(|entry| ids.contains(entry))
                    .or_else(|| ids.first());
                let mut selected_row = 0;
                for entry in ids.iter() {
                    let AgentEntry::Subagent(id) = entry else {
                        continue;
                    };
                    let job = live(id);
                    let child = children.get(id);
                    let mode = child.map_or("Agent", |(mode, _)| *mode);
                    let status = job
                        .map(|j| format!("{} · {}s", j.status, j.elapsed_ms / 1000))
                        .or_else(|| child.map(|(_, c)| c.status.clone()))
                        .unwrap_or_default();
                    let chosen = selected == Some(entry);
                    let marker = if chosen { "›" } else { " " };
                    if chosen {
                        selected_row = rows.len();
                    }
                    let action = ClickAction::AgentDetail(id.clone());
                    rows.push(
                        label(
                            if chosen { &t.accent } else { &t.text },
                            &format!("{marker} {mode} · {status} · {id}"),
                        )
                        .with_action(0, width, action.clone()),
                    );
                    let summary = child
                        .map(|(_, c)| c)
                        .and_then(|c| {
                            if c.status == "blocked" && !c.detail.is_empty() {
                                return Some(c.detail.as_str());
                            }
                            c.tools
                                .iter()
                                .find(|t| t.status == "running")
                                .or_else(|| c.tools.front())
                                .map(|t| t.summary.as_str())
                                .or_else(|| (!c.task.is_empty()).then_some(c.task.as_str()))
                                .or_else(|| {
                                    (!c.detail.is_empty() && c.detail != c.status)
                                        .then_some(c.detail.as_str())
                                })
                        })
                        .or_else(|| job.map(|j| j.label.as_str()));
                    if let Some(text) = summary {
                        rows.push(
                            label(&t.muted, &format!("  {text}")).with_action(0, width, action),
                        );
                    }
                }
                if !has_subagents {
                    rows.push(label(&t.dim, "No subagents in this chat."));
                }
                for entry in ids.iter() {
                    let AgentEntry::Shell(id) = entry else {
                        continue;
                    };
                    let Some(job) = jobs.iter().find(|j| &j.key.id == id) else {
                        continue;
                    };
                    let chosen = selected == Some(entry);
                    let marker = if chosen { "›" } else { " " };
                    if chosen {
                        selected_row = rows.len();
                    }
                    rows.push(
                        label(
                            if chosen { &t.accent } else { &t.text },
                            &format!(
                                "{marker} {} · {}s · {}",
                                job.key.id,
                                job.elapsed_ms / 1000,
                                job.status
                            ),
                        )
                        .with_action(0, width, ClickAction::JobDetail(job.key.id.clone())),
                    );
                }
                if !ids.is_empty() {
                    let span = if matches!(selected, Some(AgentEntry::Subagent(_))) {
                        2
                    } else {
                        1
                    };
                    offset = (selected_row + span).saturating_sub(height).min(selected_row);
                }
            }
        }
        Files | Diff => {
            let selected = panel.selected(&state.items);
            let Some(idx) = selected else {
                panel.max_offset.store(0, Ordering::Relaxed);
                return vec![label(&t.muted, "No file changes recorded in this chat.")];
            };
            let indices: Vec<_> = changes(&state.items).collect();
            let pos = indices.iter().position(|&i| i == idx).unwrap_or_default();
            let ledger = rail::analyze_chat_changes(&state.items, Some(&session.cwd));
            if tab == Files {
                let start = (pos + 1).saturating_sub(height);
                for &i in indices.iter().skip(start).take(height) {
                    if let TranscriptItem::ToolCall {
                        name,
                        args_summary,
                        diff,
                        ..
                    } = &state.items[i]
                    {
                        let prefix = if i == idx { "›" } else { " " };
                        let is_undo = rail::is_undo_edit_tool(name, args_summary);
                        let is_undone = !is_undo && ledger.undone_items.contains(&i);
                        let color = if i == idx {
                            &t.accent
                        } else if is_undo || is_undone {
                            &t.dim
                        } else {
                            &t.text
                        };
                        let mut left = SpanLineBuilder::new();
                        left.push_styled(
                            color,
                            &clean(&format!(" {prefix} {name}  {args_summary}")),
                        );
                        let mut right = SpanLineBuilder::new();
                        if is_undo {
                            right.push_styled(&t.dim, " reverted ");
                        } else if is_undone {
                            right.push_styled(&t.dim, " undone ");
                        } else if let Some(diff) = diff {
                            let (add, del) = diff_counts(diff);
                            right.push_styled(&t.tool_success, &format!(" +{add}"));
                            right.push_styled(&t.tool_error, &format!(" −{del} "));
                        }
                        rows.push(left_right_rendered(left, right, width).with_action(
                            0,
                            width,
                            ClickAction::Inspect(Diff, Some(i)),
                        ));
                    }
                }
                offset = 0;
            } else if let TranscriptItem::ToolCall {
                id,
                name,
                args_summary,
                diff,
                ..
            } = &state.items[idx]
            {
                let is_undo = rail::is_undo_edit_tool(name, args_summary);
                let suffix = if is_undo {
                    " (reverted)"
                } else if ledger.undone_items.contains(&idx) {
                    " (undone)"
                } else {
                    ""
                };
                rows.push(label(
                    &t.accent,
                    &format!("{}/{} · {name}  {args_summary}{suffix}", pos + 1, indices.len()),
                ));
                // A streaming turn may repaint this view many times per second.
                // Keep just one bounded preview and clone only the lines in the viewport.
                let redact_secrets = session
                    .try_sandbox_config()
                    .is_none_or(|cfg| cfg.redact_secrets);
                let has_diff = diff.is_some();
                let session_leaf = if !has_diff && !is_undo {
                    session.session().leaf_id()
                } else {
                    None
                };
                let build_lines = || {
                    let mut lines = Vec::new();
                    if let Some(diff) = diff {
                        let (bounded, truncated) = bound_preview_slice(
                            diff,
                            MAX_INSPECTOR_DIFF_BYTES,
                            MAX_INSPECTOR_DIFF_LINES,
                        );
                        let source = redact_if_needed(bounded, redact_secrets);
                        transcript::render_tool_call_diff_lines(
                            &source,
                            width,
                            t,
                            &mut lines,
                            true,
                        );
                        if truncated {
                            lines.push(t.fg(&t.dim, " … diff truncated"));
                        }
                    } else {
                        let msg = if is_undo {
                            "File reverted · no patch recorded"
                        } else {
                            "File written · no patch recorded"
                        };
                        lines.push(t.fg(&t.muted, &format!(" {}", clean(msg))));
                        // Read only already visible write arguments, never the file on disk.
                        if let Some(text) = written_text(session, id) {
                            let (bounded, truncated) = bound_preview_slice(
                                text,
                                MAX_INSPECTOR_WRITE_BYTES,
                                MAX_INSPECTOR_WRITE_LINES,
                            );
                            let redacted = redact_if_needed(bounded, redact_secrets);
                            let safe = mehh_tui::sanitize_terminal_text_cow(&redacted, true);
                            let mut iter = safe.lines().peekable();
                            for line in iter.by_ref().take(MAX_INSPECTOR_WRITE_LINES) {
                                let expanded = expand_tabs_cow(line);
                                lines.extend(wrap_text_with_ansi(
                                    &format!(" │ {expanded}"),
                                    width,
                                ));
                            }
                            if truncated || iter.peek().is_some() {
                                lines.push(t.fg(&t.dim, " … partial preview"));
                            }
                        }
                    }
                    lines
                };
                let capacity = height.saturating_sub(rows.len());
                if let Some(revision) = state.items.revision_of(idx) {
                    let mut cache = mehh_ai::lock_recover(&panel.patch);
                    if cache.as_ref().is_none_or(|c| {
                        c.item_idx != idx
                            || c.revision != revision
                            || c.theme_generation != state.theme_generation
                            || c.width != width
                            || c.redact_secrets != redact_secrets
                            || c.has_diff != has_diff
                            || (!has_diff
                                && !is_undo
                                && c.session_leaf.as_deref() != session_leaf)
                    }) {
                        *cache = Some(CachedPatch {
                            item_idx: idx,
                            revision,
                            theme_generation: state.theme_generation,
                            width,
                            redact_secrets,
                            has_diff,
                            session_leaf: session_leaf.map(str::to_owned),
                            lines: build_lines(),
                        });
                    }
                    if let Some(c) = cache.as_ref() {
                        let max = c.lines.len().saturating_sub(capacity);
                        panel.max_offset.store(max, Ordering::Relaxed);
                        rows.extend(
                            c.lines
                                .iter()
                                .skip(offset.min(max))
                                .take(capacity)
                                .cloned()
                                .map(RenderedLine::plain),
                        );
                        rows.truncate(height);
                        return rows;
                    }
                } else {
                    let lines = build_lines();
                    let max = lines.len().saturating_sub(capacity);
                    panel.max_offset.store(max, Ordering::Relaxed);
                    rows.extend(
                        lines
                            .into_iter()
                            .skip(offset.min(max))
                            .take(capacity)
                            .map(RenderedLine::plain),
                    );
                    rows.truncate(height);
                    return rows;
                }
            }
        }
        Info => {
            let m = compute_context_metrics(state, session);
            rows.push(label(&t.accent, "Session"));
            let mut wrap = |color: &str, text: &str| {
                rows.extend(
                    wrap_text_with_ansi(&format!(" {}", clean(text)), width)
                        .into_iter()
                        .map(|s| RenderedLine::plain(t.fg(color, &s))),
                );
            };
            wrap(&t.text, &session.model.name);
            wrap(&t.dim, session.session().session_id());
            wrap(
                &t.muted,
                &format!("{} · {:?}", session.model.provider, session.workflow()),
            );
            wrap(&t.muted, &session.cwd.to_string_lossy());
            if let Some(branch) = &state.branch_label {
                wrap(&t.text, &format!("git {branch}"));
            }
            if let Some((badge, color)) = sandbox_badge(session, t) {
                rows.push(label(color, badge));
            }
            rows.push(label(&t.accent, "Usage"));
            rows.push(RenderedLine::plain(format!(
                " {}  {}%",
                ctx_bar(m.ctx_pct, t),
                m.ctx_pct
            )));
            rows.push(label(
                &t.text,
                &format!(
                    "{} in · {} out",
                    state.total_input_tokens, state.total_output_tokens
                ),
            ));
            rows.push(label(
                &t.muted,
                &format!(
                    "{} cached · {}",
                    state.total_cache_read_tokens, m.cost_label
                ),
            ));
        }
    }
    let max = rows.len().saturating_sub(height);
    panel.max_offset.store(max, Ordering::Relaxed);
    rows.into_iter()
        .skip(offset.min(max))
        .take(height)
        .collect()
}

pub(super) fn render(
    state: &InteractiveState,
    editor: &Editor,
    session: &AgentSession,
    width: usize,
    height: usize,
) -> Vec<String> {
    let t = &state.theme;
    let panel = &state.inspector;
    let tab = panel.tab.unwrap_or(Agents);
    let w = if width >= 120 {
        (width * 2 / 5)
            .saturating_add_signed(panel.size as isize * 8)
            .clamp(40, width - 61)
    } else {
        width
    };
    let x = width - w;
    let left = if x > 0 {
        let disconnected = state.connected_provider_count == 0
            && !session.model.provider.eq_ignore_ascii_case("faux");
        chat_frame(state, editor, session, x - 1, height, false, disconnected)
    } else {
        Vec::new()
    };
    let mut tabs = SpanLineBuilder::new();
    for (key, name) in TABS {
        let active = key == tab;
        let title = if active {
            format!("[{name}]")
        } else {
            format!(" {name} ")
        };
        tabs.push_clickable(
            if active { &t.accent } else { &t.muted },
            &title,
            ClickAction::Inspect(key, panel.selected),
        );
    }
    let mut rows = if tabs.col <= w {
        vec![tabs.finish(w)]
    } else {
        vec![RenderedLine::plain(t.fg(&t.accent, &format!("[{tab:?}]")))]
    };
    let hint = match tab {
        Files if w < 40 => "↑↓ select · Enter diff",
        Files => "↑↓ select · Enter diff · newest first",
        Diff if w < 40 => "[ ] change · ↑↓ scroll",
        Diff => "[ ] change · ↑↓ scroll · Enter files",
        Agents if panel.agent_detail => "↑↓ scroll · Enter back",
        Agents => "↑↓ select · Enter details · Alt+J jobs",
        Info => "↑↓ scroll",
    };
    if height > 4 {
        rows.push(RenderedLine::plain(t.fg(&t.dim, &format!(" {hint}"))));
    }
    let available = height.saturating_sub(rows.len() + 1);
    rows.extend(body(state, session, tab, w, available));
    rows.resize_with(height.saturating_sub(1).max(1), || {
        RenderedLine::plain(String::new())
    });
    let footer = if panel.agent_detail {
        " Esc back · Tab switch"
    } else if x > 0 {
        " Esc close · Tab switch · +/- resize"
    } else {
        " Esc close · Tab switch"
    };
    rows.push(RenderedLine::plain(t.fg(&t.accent, footer)).with_action(
        0,
        10,
        ClickAction::CloseInspector,
    ));
    let mut regions = mehh_ai::lock_recover(&state.click_regions);
    regions.clear();
    let sep = t.fg(&t.border_accent, "│");
    rows.into_iter()
        .take(height)
        .enumerate()
        .map(|(row, line)| {
            for (start, end, action) in line.regions {
                regions.push(ClickRegion {
                    row,
                    col_start: x + start,
                    col_end: x + end.min(w),
                    action,
                });
            }
            let text = truncate_to_width(&line.text, w, "…", false);
            let right = paint_surface_row(&text, w, surface_bg(t), t.reset());
            if x == 0 {
                right
            } else {
                let chat = left
                    .get(row)
                    .map_or("", String::as_str)
                    .replace(mehh_tui::CURSOR_MARKER, "");
                stitch_left_sep_and_rail(&chat, x - 1, Some(&sep), Some(&right), t.reset())
            }
        })
        .collect()
}
