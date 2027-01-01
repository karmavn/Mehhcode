use super::*;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TurnStamp {
    generation: u64,
    turn: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JobKey {
    generation: u64,
    pub(crate) id: String,
}

impl JobKey {
    fn shell_id(&self) -> Option<u64> {
        self.id.strip_prefix("shell/")?.parse().ok()
    }
}

pub(crate) struct JobRow {
    pub key: JobKey,
    pub(crate) label: String,
    pub(crate) elapsed_ms: u64,
    pub(crate) status: String,
    pub can_stop: bool,
    pub can_promote: bool,
}

pub(crate) struct Shell {
    pub name: String,
    pub started: std::time::Instant,
    pub updated: bool,
    pub seen_id: Option<u64>,
}

#[derive(Default)]
pub(crate) enum View {
    #[default]
    List,
    Detail(JobKey),
    Stop(JobKey),
    Promote(JobKey),
    Steer(JobKey, String),
}

impl View {
    pub(crate) fn kind(&self) -> u8 {
        match self {
            Self::List => 0,
            Self::Detail(_) => 1,
            Self::Stop(_) => 2,
            Self::Promote(_) => 3,
            Self::Steer(_, _) => 4,
        }
    }
}

#[derive(Default)]
pub(crate) struct Jobs {
    pub stamp: TurnStamp,
    pub shells: HashMap<String, Shell>,
    pub view: View,
    rendered_view_kind: u8,
    pub pasted: bool,
}

impl Jobs {
    pub fn advance_turn(&mut self) -> TurnStamp {
        self.stamp.turn = self.stamp.turn.wrapping_add(1);
        self.shells.clear();
        self.stamp
    }

    pub fn reset_session(&mut self) {
        self.advance_turn();
        self.stamp.generation = self.stamp.generation.wrapping_add(1);
        self.view = View::List;
        self.rendered_view_kind = 0;
    }
}

fn can_promote_session(session: &AgentSession) -> bool {
    session.trusted
        && !session.no_approve()
        && session
            .inspection_manager
            .try_mode()
            .is_some_and(|mode| mode != mehh_coding_agent::tool_inspection::PermissionMode::Chat)
        && session.sandbox_config_snapshot().policy == mehh_sandbox::SandboxPolicy::ReadOnly
}

pub(crate) fn job_rows(state: &InteractiveState, session: &AgentSession) -> Vec<JobRow> {
    let generation = state.jobs.stamp.generation;
    let mut rows: Vec<_> = session
        .subagent_control()
        .list()
        .into_iter()
        .map(|child| JobRow {
            key: JobKey {
                generation,
                id: format!("agent/{}", child.agent_id),
            },
            label: if let Some(model) = child.model {
                let u = child.usage;
                let tokens = u.input.saturating_add(u.output).saturating_add(u.cache_read).saturating_add(u.cache_write);
                let cost = if u.cost.total.is_finite() && u.cost.total > 0.0 {
                    format!("~${:.4}", u.cost.total)
                } else {
                    "n/a".into()
                };
                format!("{} · {model} · {tokens} tok · {cost}", child.mode)
            } else { format!("{} · awaiting usage", child.mode) },
            elapsed_ms: child.elapsed_ms.max(0) as u64,
            status: "running".into(),
            can_stop: true,
            can_promote: false,
        })
        .collect();
    let active = session.shell_jobs().active();
    let completed = session.shell_jobs().completed();
    let completed_ids: std::collections::HashSet<u64> = completed.iter().map(|j| j.id).collect();
    for (call, shell) in &state.jobs.shells {
        let mut matching = active.iter().filter(|job| &job.call == call).peekable();
        let elapsed_ms = shell.started.elapsed().as_millis() as u64;
        if matching.peek().is_none() {
            if shell.seen_id.is_some_and(|id| completed_ids.contains(&id)) {
                continue;
            }
            rows.push(JobRow {
                key: JobKey {
                    generation,
                    id: format!("shell/pending/{call}"),
                },
                label: shell.name.clone(),
                elapsed_ms,
                status: "unavailable".into(),
                can_stop: false,
                can_promote: false,
            });
        }
        rows.extend(matching.map(|job| {
            JobRow {
                key: JobKey {
                    generation,
                    id: format!("shell/{}", job.id),
                },
                label: shell.name.clone(),
                elapsed_ms,
                status: if job.stopping {
                    "stopping"
                } else if shell.updated {
                    "active"
                } else {
                    "running"
                }
                .into(),
                can_stop: !job.stopping,
                can_promote: !job.stopping && !job.background && can_promote_session(session),
            }
        }));
    }
    for job in active
        .iter()
        .filter(|j| !state.jobs.shells.contains_key(&j.call))
    {
        rows.push(JobRow {
            key: JobKey {
                generation,
                id: format!("shell/{}", job.id),
            },
            label: "shell".into(),
            elapsed_ms: job.elapsed_ms,
            status: if job.stopping {
                "stopping"
            } else if job.background {
                "background"
            } else {
                "running"
            }
            .into(),
            can_stop: !job.stopping,
            can_promote: false,
        });
    }
    for job in completed {
        rows.push(JobRow {
            key: JobKey {
                generation,
                id: format!("shell/{}", job.id),
            },
            label: "shell".into(),
            elapsed_ms: job.elapsed_ms,
            status: job.status.into(),
            can_stop: false,
            can_promote: false,
        });
    }
    rows.sort_by(|a, b| a.key.id.cmp(&b.key.id));
    rows
}

/// Returns currently active subagent and shell job rows from the canonical `job_rows` view.
pub(crate) fn active_job_rows(state: &InteractiveState, session: &AgentSession) -> Vec<JobRow> {
    let mut rows = job_rows(state, session);
    rows.retain(|r| r.can_stop || r.status == "stopping");
    rows
}

/// Returns `(can_stop, can_promote, can_steer)` for the currently selected job row or active sub-view target.
pub(crate) fn selected_caps(state: &InteractiveState, session: &AgentSession) -> (bool, bool, bool) {
    let target_id = match &state.jobs.view {
        View::List => state
            .selector
            .as_ref()
            .and_then(|s| s.list.selected_item())
            .map(|i| i.id.as_str()),
        View::Detail(k) | View::Stop(k) | View::Promote(k) | View::Steer(k, _) => Some(k.id.as_str()),
    };
    let Some(id) = target_id.filter(|s| !s.is_empty()) else {
        return (false, false, false);
    };
    let generation = state.jobs.stamp.generation;
    let rows = job_rows(state, session);
    let Some(row) = rows
        .iter()
        .find(|r| r.key.generation == generation && r.key.id == id)
    else {
        return (false, false, false);
    };
    (row.can_stop, row.can_promote, row.key.id.starts_with("agent/"))
}

pub(crate) fn is_open(state: &InteractiveState) -> bool {
    state
        .selector
        .as_ref()
        .is_some_and(|s| s.kind == SelectorKind::Jobs)
}

pub(crate) fn open(state: &mut InteractiveState, session: &AgentSession) {
    if state.open_modal(Selector {
        kind: SelectorKind::Jobs,
        list: SelectList::new(Vec::new(), 10),
        settings_list: None,
    }) {
        state.jobs.view = View::List;
        state.jobs.rendered_view_kind = 0;
        refresh(state, session);
    }
}

pub(crate) fn child_rows(items: &[TranscriptItem]) -> impl Iterator<Item = (&str, &SubagentChildRow)> {
    items.iter().rev().filter_map(|item| match item {
        TranscriptItem::Subagent { mode, children, .. } => Some((mode.as_str(), children)),
        _ => None,
    }).flat_map(|(mode, children)| children.iter().map(move |child| (mode, child)))
}

fn clean(text: &str) -> String {
    mehh_tui::sanitize_terminal_text(text, false)
}

pub(crate) fn refresh(state: &mut InteractiveState, session: &AgentSession) {
    if !is_open(state) {
        return;
    }
    let active_shells = session.shell_jobs().active();
    for (call, shell) in &mut state.jobs.shells {
        if let Some(job) = active_shells.iter().find(|job| &job.call == call) {
            shell.seen_id = Some(job.id);
        }
    }
    let rows = job_rows(state, session);
    let Some(selector) = state.selector.as_mut() else {
        return;
    };
    let list = &mut selector.list;
    let selected = list.selected_item().map(|item| item.id.clone());
    let mut items = Vec::new();
    match &state.jobs.view {
        View::List => {
            let count = rows.len();
            for (i, row) in rows.into_iter().enumerate() {
                let branch = if i+1 == count { "└─" } else { "├─" };
                let (mode, metrics) = row.label.split_once(" · ").unwrap_or((&row.label, ""));
                let label = format!("{branch} {} · {}s", clean(mode), row.elapsed_ms / 1000);
                let details = if metrics.is_empty() {
                    format!("{} · {}", row.status, clean(&row.key.id))
                } else {
                    format!("{} · {} · {}", clean(metrics), row.status, clean(&row.key.id))
                };
                items.push(SelectItem::new(row.key.id, label).with_description(details));
            }
            if items.is_empty() {
                items.push(SelectItem::new("", "No running jobs"));
            }
        }
        View::Detail(key) | View::Stop(key) | View::Promote(key) | View::Steer(key, _) => {
            let Some(row) = rows.iter().find(|r| &r.key == key) else {
                state.jobs.view = View::List;
                state.push_item(TranscriptItem::System("Job no longer registered.".into()));
                refresh(state, session);
                return;
            };
            let action = match &state.jobs.view {
                View::Promote(_) => "Run in background for this session? y / n".into(),
                View::Stop(k) if k.shell_id().is_some() => "Stop this shell? y / n".into(),
                View::Stop(_) => "Stop this agent? y / n".into(),
                View::Steer(_, text) => {
                    format!("Steer: {}▏", events::format_modal_text_display(text))
                }
                _ => format!(
                    "{} · {} ms · {}",
                    clean(&row.label),
                    row.elapsed_ms,
                    row.status
                ),
            };
            items.push(SelectItem::new(&key.id, action));
            items.push(SelectItem::new("", clean(&key.id)));
            if matches!(state.jobs.view, View::Detail(_)) {
                if let Some(id) = key.id.strip_prefix("agent/") {
                    if let Some((_, child)) = child_rows(&state.items).find(|(_, c)| c.child_id == id) {
                        if !child.task.is_empty() {
                            items.push(SelectItem::new("", clean(&child.task)));
                        }
                        if child.status == "blocked" {
                            let detail = clean(&child.detail);
                            if !detail.trim().is_empty() {
                                items.push(SelectItem::new("", detail));
                            }
                        }
                        for tool in child.tools.iter().take(10usize.saturating_sub(items.len())) {
                            let line = format!("{} · {}", tool.status, tool.summary);
                            items.push(SelectItem::new("", clean(&line)));
                        }
                    }
                }
                if let Some(tail) = key.shell_id().and_then(|id| session.shell_jobs().tail(id)) {
                    let mut last_lines: Vec<&str> = tail.lines().rev().take(8).collect();
                    last_lines.reverse();
                    for line in last_lines {
                        items.push(SelectItem::new("", clean(line)));
                    }
                }
            }
        }
    }
    let view_kind = state.jobs.view.kind();
    let view_changed = state.jobs.rendered_view_kind != view_kind;
    state.jobs.rendered_view_kind = view_kind;
    if view_changed
        || list
            .items
            .iter()
            .map(|i| &i.id)
            .ne(items.iter().map(|i| &i.id))
    {
        state.bump_modal_generation();
    }
    let mut next = SelectList::new(items, 10);
    next.selected = next
        .items
        .iter()
        .position(|i| Some(&i.id) == selected.as_ref())
        .unwrap_or(0);
    if let Some(selector) = state.selector.as_mut() {
        selector.list = next;
    }
}

pub(crate) fn handle_key(key: &str, session: &AgentSession, state: &mut InteractiveState) {
    if key == "escape" {
        state.close_modal();
        return;
    }
    if state.selector.is_none() {
        return;
    }
    if matches!(state.jobs.view, View::List | View::Detail(_)) {
        let selected_id = state
            .selector
            .as_ref()
            .and_then(|s| s.list.selected_item())
            .map(|i| i.id.clone());
        let Some(id) = selected_id else {
            return;
        };
        let target = JobKey {
            generation: state.jobs.stamp.generation,
            id,
        };
        let child = target.id.starts_with("agent/");
        match key {
            "up" if matches!(state.jobs.view, View::List) => {
                if let Some(selector) = state.selector.as_mut() {
                    selector.list.move_up();
                }
            }
            "down" if matches!(state.jobs.view, View::List) => {
                if let Some(selector) = state.selector.as_mut() {
                    selector.list.move_down();
                }
            }
            "enter" if matches!(state.jobs.view, View::Detail(_)) => {
                state.jobs.view = View::List;
            }
            "enter" if !target.id.is_empty() => state.jobs.view = View::Detail(target),
            "x" => {
                if job_rows(state, session)
                    .iter()
                    .any(|r| r.key == target && r.can_stop)
                {
                    state.jobs.view = View::Stop(target);
                }
            }
            "b" => {
                if job_rows(state, session)
                    .iter()
                    .any(|r| r.key == target && r.can_promote)
                {
                    state.jobs.view = View::Promote(target);
                }
            }
            "s" if child => state.jobs.view = View::Steer(target, String::new()),
            _ => {}
        }
        refresh(state, session);
        return;
    }
    let control = session.subagent_control();
    let mut extra_hint: Option<&'static str> = None;
    let notice = match &mut state.jobs.view {
        View::Promote(target) => match key {
            "y" if target.generation != state.jobs.stamp.generation => Some("Session changed."),
            "y" if !can_promote_session(session) =>
                Some("Foreground only. Background work requires a trusted read-only sandbox and active permissions."),
            "y" => Some(match target.shell_id().map(|id| session.shell_jobs().promote(id)) {
                Some(Ok(())) => "Background shell started. Check /jobs for status.",
                Some(Err(reason)) => reason,
                None => "Shell no longer registered.",
            }),
            "n" => { state.jobs.view = View::List; None }
            _ => None,
        },
        View::Stop(target) => match key {
            "y" if target.generation != state.jobs.stamp.generation => Some("Session changed."),
            "y" if target.shell_id().is_some() => Some(
                if target
                    .shell_id()
                    .is_some_and(|id| session.shell_jobs().stop(id))
                {
                    "Stop requested. Waiting for shell shutdown."
                } else {
                    "Shell already stopping or finished."
                },
            ),
            "y" => Some(
                if target
                    .id
                    .strip_prefix("agent/")
                    .is_some_and(|id| control.kill(id))
                {
                    "Stop requested. Waiting for agent shutdown."
                } else {
                    "Job no longer registered."
                },
            ),
            "n" => {
                state.jobs.view = View::List;
                None
            }
            _ => None,
        },
        View::Steer(target, text) => match key {
            "enter" if target.generation != state.jobs.stamp.generation => Some("Session changed."),
            "enter" if text.trim().is_empty() => {
                extra_hint = Some("Enter steering message first, or press Esc to close.");
                None
            }
            "enter" => {
                Some(if events::is_sensitive_prompt_entry(text) {
                    "Sensitive input was not sent."
                } else if target
                    .id
                    .strip_prefix("agent/")
                    .is_some_and(|id| control.steer(id, text.trim()))
                {
                    "Steering queued for agent."
                } else {
                    "Job no longer registered."
                })
            }
            other => {
                let _ = events::apply_modal_text_key(text, other, events::MODAL_TEXT_MAX_BYTES);
                None
            }
        },
        View::List | View::Detail(_) => unreachable!(),
    };
    if let Some(msg) = extra_hint {
        state.push_item(TranscriptItem::System(msg.into()));
    }
    if let Some(msg) = notice {
        state.jobs.view = View::List;
        state.push_item(TranscriptItem::System(msg.into()));
    }
    refresh(state, session);
}
