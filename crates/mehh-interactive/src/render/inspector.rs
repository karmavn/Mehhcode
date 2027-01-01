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

struct CachedPatch {
    revision: u64,
    theme_generation: u64,
    width: usize,
    lines: Vec<String>,
}

#[derive(Default)]
pub(crate) struct Inspector {
    patch: Mutex<Option<CachedPatch>>,
    pub(crate) tab: Option<InspectorTab>,
    selected: Option<usize>,
    offset: usize,
    max_offset: AtomicUsize,
    size: i8,
}

pub(super) fn changed(item: &TranscriptItem) -> bool {
    matches!(item, TranscriptItem::ToolCall { name, args_summary, status, is_error: false, diff, .. }
        if status == "completed" && (diff.is_some() || name == "write" ||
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
        self.tab = Some(tab);
        self.selected = item;
        self.offset = 0;
    }

    pub(crate) fn close(&mut self) {
        *mehh_ai::lock_recover(&self.patch) = None;
        self.tab = None;
        self.selected = None;
        self.offset = 0;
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
        match key {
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
                if call.id == id && call.name == "write" {
                    call.arguments.get("content")?.as_str()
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
            let active = crate::jobs::active_job_rows(state, session);
            rows.push(
                label(&t.accent, &format!("Live jobs · {}", active.len())).with_action(
                    0,
                    width,
                    ClickAction::OpenJobs,
                ),
            );
            for job in active {
                let action = ClickAction::JobDetail(job.key.id.clone());
                rows.push(
                    label(
                        &t.text,
                        &format!(
                            "› {} · {}s · {}",
                            job.key.id,
                            job.elapsed_ms / 1000,
                            job.status
                        ),
                    )
                    .with_action(0, width, action.clone()),
                );
                rows.push(
                    label(&t.muted, &format!("  {}", job.label)).with_action(0, width, action),
                );
            }
            rows.push(label(&t.muted, "Subagent activity"));
            for item in state.items.iter().rev() {
                if let TranscriptItem::Subagent {
                    mode,
                    status,
                    children,
                    is_error,
                    ..
                } = item
                {
                    let icon = status_icon(status, *is_error, state.loader.frame, t);
                    rows.push(RenderedLine::plain(format!(
                        " {icon} {} · {}",
                        clean(mode),
                        clean(status)
                    )));
                    for child in children {
                        let detail = if child.detail == child.status {
                            ""
                        } else {
                            &child.detail
                        };
                        let text = clean(&format!(
                            "  {} · {} · {}  {}",
                            child.child_id, child.label, child.status, detail
                        ));
                        rows.extend(
                            wrap_text_with_ansi(&t.fg(&t.muted, &text), width)
                                .into_iter()
                                .map(RenderedLine::plain),
                        );
                    }
                }
            }
            if rows.len() == 2 {
                rows.push(label(&t.dim, "No subagents in this chat."));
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
                        let color = if i == idx { &t.accent } else { &t.text };
                        let mut left = SpanLineBuilder::new();
                        left.push_styled(
                            color,
                            &clean(&format!(" {prefix} {name}  {args_summary}")),
                        );
                        let mut right = SpanLineBuilder::new();
                        if let Some(diff) = diff {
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
                rows.push(label(
                    &t.accent,
                    &format!("{}/{} · {name}  {args_summary}", pos + 1, indices.len()),
                ));
                if let Some(diff) = diff {
                    // A streaming turn may repaint this view many times per second.
                    // Keep just one patch and clone only the lines in the viewport.
                    let revision = state.items.revision_of(idx).unwrap_or_default();
                    let mut cache = mehh_ai::lock_recover(&panel.patch);
                    if cache.as_ref().is_none_or(|c| {
                        c.revision != revision
                            || c.theme_generation != state.theme_generation
                            || c.width != width
                    }) {
                        let mut lines = Vec::new();
                        transcript::render_tool_call_diff_lines(diff, width, t, &mut lines, true);
                        *cache = Some(CachedPatch {
                            revision,
                            theme_generation: state.theme_generation,
                            width,
                            lines,
                        });
                    }
                    if let Some(c) = cache.as_ref() {
                        let capacity = height.saturating_sub(rows.len());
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
                    rows.push(label(&t.muted, "File written · no patch recorded"));
                    // Read only already visible write arguments, never the file on disk.
                    if let Some(text) = written_text(session, id) {
                        let end = text.floor_char_boundary(text.len().min(16384));
                        let safe = mehh_tui::sanitize_terminal_text_cow(&text[..end], true);
                        for line in safe.lines().take(200) {
                            rows.extend(
                                wrap_text_with_ansi(&format!(" │ {line}"), width)
                                    .into_iter()
                                    .map(RenderedLine::plain),
                            );
                        }
                        if end < text.len() || safe.lines().nth(200).is_some() {
                            rows.push(label(&t.dim, "… partial preview"));
                        }
                    }
                }
            }
        }
        Info => {
            let m = compute_context_metrics(state, session);
            rows.push(label(&t.accent, "Session"));
            rows.push(label(&t.text, &session.model.name));
            rows.push(label(&t.dim, session.session().session_id()));
            rows.push(label(
                &t.muted,
                &format!("{} · {:?}", session.model.provider, session.workflow()),
            ));
            rows.push(label(&t.muted, &session.cwd.to_string_lossy()));
            if let Some(branch) = &state.branch_label {
                rows.push(label(&t.text, &format!("git {branch}")));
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
        Agents => "↑↓ scroll · Alt+J manage jobs",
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
    let footer = if x > 0 {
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
                let chat = left[row].replace(mehh_tui::CURSOR_MARKER, "");
                stitch_left_sep_and_rail(&chat, x - 1, Some(&sep), Some(&right), t.reset())
            }
        })
        .collect()
}
