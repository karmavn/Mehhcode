use super::*;
use mehh_coding_agent::system_prompt::split_system_prompt;

mod auth;
mod autocomplete;
mod settings_ui;

pub use auth::{perform_login, perform_login_with_prompt, perform_logout, refresh_session_api_key};
pub(super) use auth::{
    apply_interactive_model_switch, apply_interactive_resolved_model,
    connected_providers_with_session, disconnect_provider, load_interactive_registry,
    load_interactive_registry_from_paths, open_connect_for_provider,
    open_connect_provider_selector, open_connect_provider_selector_with, open_model_selector,
    refresh_connected_state,
};
#[cfg(test)]
pub(super) use auth::oauth_login_http_client;

pub use settings_ui::{copy_toggle, persist_settings, thinking_level_label};
pub(super) use settings_ui::{
    PERMISSION_MODES, apply_setting_cycle_dir, apply_setting_value,
    apply_theme_choice, apply_theme_cycle_async, available_themes_cached_async,
    cycle_session_thinking, discover_available_themes, effective_permission_mode,
    effective_settings_snapshot, parse_thinking_level_str, permission_mode_description,
    permission_mode_label, permission_rule_status_message, persist_settings_keys_async,
    refresh_settings_selector_with_status, set_session_thinking_level, settings_selected_id,
    settings_selector_items_from_list, sync_settings_list_selection, sync_theme_preview,
    thinking_level_description, update_selector_filter,
};
#[cfg(test)]
pub(super) use settings_ui::{
    apply_setting_cycle, build_settings_list, build_settings_list_with_themes,
    refresh_settings_selector, settings_selector_items,
};
#[cfg(not(test))]
use settings_ui::build_settings_list_with_themes;
use settings_ui::{
    available_themes_with_current,
    select_list_preselected, theme_description, thinking_levels_for_model,
};

#[cfg(test)]
pub(super) use autocomplete::{
    slash_argument_candidates, slash_command_candidates_with_session,
    update_autocomplete_with_context, update_autocomplete_with_cwd,
};
pub(super) use autocomplete::update_autocomplete_for_state;

const BUILTIN_SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/connect", "Connect a provider (OAuth, API key, or custom endpoint)"),
    ("/settings", "Open settings panel (or filter/set: /settings <query|key val>)"),
    ("/mode", "Pick permission mode (chat / approve / smart_approve / auto)"),
    ("/sandbox", "Inspect or configure sandbox policy, network allowlist, and audit log"),
    ("/model", "Switch active model"),
    ("/thinking", "Set thinking effort (off / minimal / low / medium / high / xhigh / max)"),
    ("/theme", "Pick color theme with live preview"),
    ("/scoped-models", "Configure models for quick cycling"),
    ("/help", "Show commands and shortcuts"),
    ("/new", "Start a fresh session"),
    ("/handoff", "Start a clean child session seeded with MOIM, features, progress, and git status"),
    ("/sessions", "Switch session or start a new session"),
    ("/resume", "Resume a saved session"),
    ("/compact", "Summarize older history"),
    ("/tree", "Browse and switch session branches"),
    ("/fork", "Fork session into a new one"),
    ("/clone", "Clone the current session"),
    ("/name", "Set or view session name"),
    ("/workflow", "Inspect the effective workflow and tool limits"),
    ("/queue", "List queued input or cancel one message by ID"),
    ("/session", "Show session info and context stats"),
    ("/export", "Export session to JSONL file"),
    ("/import", "Import session from JSONL file"),
    ("/tools", "List active tools"),
    ("/undo", "Revert the last file edit transaction (--preview or --force)"),
    ("/mcp", "MCP server status, reconnect, and resources"),
    ("/login", "Log in to a provider (OAuth or API key)"),
    ("/logout", "Remove stored provider credential"),
    ("/follow-up", "Queue a follow-up message after current turn"),
    ("/retry", "Retry the last prompt"),
    ("/copy", "Copy last reply or /copy code N for a fenced block"),
    ("/find", "Search messages and tool previews in this chat"),
    ("/hotkeys", "Show all keyboard shortcuts"),
    ("/jobs", "Inspect running shells and subagents"),
    ("/inspect", "Explore agents, file changes, diffs and session details"),
    ("/diff", "Review tool changes in this transcript"),
    ("/rail", "Toggle the activity rail or set auto / on / off"),
    ("/sidebar", "Alias for /rail"),
    ("/reload", "Reload settings, skills, prompts, and theme"),
    ("/clear", "Clear terminal transcript"),
    ("/exit", "Exit interactive mode"),
    ("/quit", "Quit interactive mode"),
];

/// Built-in slash commands offered for autocomplete and help.
pub fn builtin_slash_commands() -> Vec<SelectItem> {
    BUILTIN_SLASH_COMMANDS
        .iter()
        .map(|&(name, desc)| SelectItem::new(name, name).with_description(desc))
        .collect()
}

pub(crate) fn find_builtin_slash_command(input: &str) -> Option<&'static str> {
    let trimmed = input.trim();
    let token = trimmed.split_whitespace().next()?;
    BUILTIN_SLASH_COMMANDS
        .iter()
        .map(|&(name, _)| name)
        .find(|name| name.eq_ignore_ascii_case(token))
}

pub(crate) fn builtin_slash_command_names() -> Vec<&'static str> {
    BUILTIN_SLASH_COMMANDS
        .iter()
        .map(|&(name, _)| name)
        .collect()
}

pub(crate) fn queue_command(session: &AgentSession, arg: Option<&str>) -> String {
    if let Some(arg) = arg {
        let mut parts = arg.split_whitespace();
        let id = match (parts.next(), parts.next(), parts.next()) {
            (Some(cmd), Some(raw_id), None) if cmd.eq_ignore_ascii_case("cancel") => {
                raw_id.strip_prefix('#').unwrap_or(raw_id).parse().ok()
            }
            _ => None,
        };
        return match id {
            Some(id) if session.cancel_queued(id) => format!("Cancelled queued input #{id}"),
            Some(id) => format!("Input #{id} is no longer queued"),
            None => "Usage: /queue [cancel ID]".into(),
        };
    }
    let mut lines = Vec::new();
    for (when, queue) in [("Next checkpoint", &session.steering_queue), ("After turn", &session.follow_up_queue)] {
        for item in mehh_ai::lock_recover(queue).entries() {
            lines.push(format!("{} #{} · {} · {} attachments", when, item.id, item.label, item.attachments));
        }
    }
    if lines.is_empty() { "No queued input".into() } else { lines.join("\n") }
}

pub(super) async fn format_sandbox_status(session: &AgentSession) -> String {
    let cfg = session.sandbox_config_snapshot();
    let status = mehh_sandbox::probe_status_for_sandbox_config(&cfg);
    let backend_name = status.backend_name().unwrap_or("none");
    let status_detail = match &status {
        mehh_sandbox::SandboxStatus::Active { .. } => "active".to_string(),
        mehh_sandbox::SandboxStatus::Partial { limitation, .. } => {
            format!("partial: {limitation}")
        }
        mehh_sandbox::SandboxStatus::Degraded { reason } => format!("degraded: {reason}"),
    };
    let stats = session.audit_log.stats_async().await;
    let domains = if cfg.allowed_domains.is_empty() {
        "(none)".to_string()
    } else {
        cfg.allowed_domains.join(", ")
    };
    let denied_str = if cfg.denied_domains.is_empty() {
        String::new()
    } else {
        format!(" | denied: {}", cfg.denied_domains.join(", "))
    };
    let roots = if cfg.extra_writable_roots.is_empty() {
        "(cwd only)".to_string()
    } else {
        cfg.extra_writable_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let log_path = stats
        .log_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "(disabled)".to_string());
    format!(
        "Sandbox Status:\n  Policy: {}\n  Trusted workspace: {}\n  Backend: {} (pref={}, {})\n  Network: {} (domains: {}{})\n  Writable roots: {}\n  Strict: {} | Secret redaction: {} | Audit log: {}\n  Audit stats: {} events, {} blocked, {} violations, {} redacted ({})",
        cfg.policy,
        session.trusted,
        backend_name,
        cfg.backend,
        status_detail,
        cfg.network,
        domains,
        denied_str,
        roots,
        cfg.strict,
        cfg.redact_secrets,
        cfg.audit_log,
        stats.total_events,
        stats.blocked_count,
        stats.violation_count,
        stats.redaction_count,
        log_path,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ToolApprovalDecision {
    pub(super) allow: bool,
    pub(super) persist_rule: bool,
    pub(super) session_rule: bool,
}

/// Maps a key press at the tool approval prompt to a decision.
/// The generic interrupt handler runs only after the selector branch returns,
/// so Ctrl+C must be handled here or it is swallowed by the prompt.
pub(super) fn tool_approval_decision(
    key_str: &str,
    keybindings: &Keybindings,
    selected_id: Option<&str>,
) -> Option<ToolApprovalDecision> {
    if keybindings.matches(key_str, TuiAction::Interrupt) {
        return Some(ToolApprovalDecision {
            allow: false,
            persist_rule: false,
            session_rule: false,
        });
    }
    let (allow, persist_rule, session_rule) = match key_str {
        "y" => (true, false, false),
        "a" => (true, false, true),
        "A" => (true, true, false),
        "n" | "escape" => (false, false, false),
        "enter" => match selected_id {
            None | Some("allow_once") => (true, false, false),
            Some("allow_session") => (true, false, true),
            Some("always_allow") => (true, true, false),
            Some(_) => (false, false, false),
        },
        _ => return None,
    };
    Some(ToolApprovalDecision {
        allow,
        persist_rule,
        session_rule,
    })
}

/// Converts a persisted message into its transcript representation, attaching tool call args when available.
fn message_to_transcript_item(
    message: &Message,
    tool_args_by_id: &std::collections::HashMap<String, &serde_json::Map<String, serde_json::Value>>,
) -> TranscriptItem {
    match message {
        Message::User(u) => {
            TranscriptItem::User(mehh_coding_agent::todo::strip_working_checklist_display(&u.content.text()))
        }
        Message::Assistant(a) => TranscriptItem::Assistant {
            thinking: a
                .content
                .iter()
                .filter_map(|b| match b {
                    AssistantContentBlock::Thinking(t) => Some(t.thinking.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            text: a.text_content(),
        },
        Message::ToolResult(tr) => {
            if tr.tool_name == "subagent" {
                let sub_obj = tr.details.as_ref().and_then(|d| d.get("subagent"));
                let mode = tool_args_by_id
                    .get(&tr.tool_call_id)
                    .and_then(|a| a.get("mode"))
                    .and_then(|v| v.as_str())
                    .or_else(|| sub_obj.and_then(|s| s.get("mode")).and_then(|v| v.as_str()))
                    .or_else(|| {
                        tr.details
                            .as_ref()
                            .and_then(|d| d.get("mode"))
                            .and_then(|v| v.as_str())
                    })
                    .unwrap_or("research")
                    .to_string();
                let status = sub_obj
                    .and_then(|s| s.get("status"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        if tr.is_error {
                            "failed".to_string()
                        } else {
                            "completed".to_string()
                        }
                    });
                let mut children: Vec<super::state::SubagentChildRow> = Vec::new();
                if let Some(arr) = sub_obj
                    .and_then(|s| s.get("children"))
                    .and_then(|c| c.as_array())
                {
                    for (idx, child) in arr.iter().enumerate() {
                        let Some(child_id) = child
                            .get("child_id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|id| !id.is_empty())
                        else {
                            continue;
                        };
                        if children.iter().any(|r| r.child_id == child_id) {
                            continue;
                        }
                        let c_status = child
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        children.push(super::state::SubagentChildRow {
                            child_id: child_id.to_string(),
                            label: format!("#{}", idx + 1),
                            status: c_status,
                            detail: String::new(),
                            ..Default::default()
                        });
                    }
                }
                if let Some(single_id) = sub_obj
                    .and_then(|s| s.get("child_id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    if !children.iter().any(|r| r.child_id == single_id) {
                        children.push(super::state::SubagentChildRow {
                            child_id: single_id.to_string(),
                            label: format!("#{}", children.len() + 1),
                            status: status.clone(),
                            detail: String::new(),
                            ..Default::default()
                        });
                    }
                }
                return TranscriptItem::Subagent {
                    id: tr.tool_call_id.clone(),
                    mode,
                    status,
                    is_error: tr.is_error,
                    children,
                };
            }
            let args_summary = tool_args_by_id
                .get(&tr.tool_call_id)
                .map(|args| super::events::format_tool_args_summary(&tr.tool_name, args))
                .unwrap_or_default();
            let output_preview = super::events::extract_tool_error_preview_and_hint(
                &tr.content,
                tr.details.as_ref(),
                tr.is_error,
            );
            TranscriptItem::ToolCall {
                id: tr.tool_call_id.clone(),
                name: tr.tool_name.clone(),
                status: if tr.is_error {
                    "failed".to_string()
                } else {
                    "completed".to_string()
                },
                is_error: tr.is_error,
                args_summary,
                output_preview,
                diff: tr
                    .details
                    .as_ref()
                    .and_then(|d| d.get("diff"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                duration_ms: tr.duration_ms,
            }
        }
        Message::System(s) => TranscriptItem::System(s.content.clone()),
    }
}

/// Rebuilds the transcript entries from the session's active branch.
pub fn rebuild_transcript_items(session: &AgentSession) -> Vec<TranscriptItem> {
    let active_entries = session.session().active_path_entries();
    let mut tool_args_by_id: std::collections::HashMap<
        String,
        &serde_json::Map<String, serde_json::Value>,
    > = std::collections::HashMap::new();
    let mut items = Vec::with_capacity(active_entries.len());
    for entry in active_entries {
        if let SessionEntryKind::Message { message } = &entry.kind {
            if let Message::Assistant(a) = message {
                for block in &a.content {
                    if let AssistantContentBlock::ToolCall(tc) = block {
                        tool_args_by_id.insert(tc.id.clone(), &tc.arguments);
                    }
                }
            }
            let item = message_to_transcript_item(message, &tool_args_by_id);
            if matches!(
                &item,
                TranscriptItem::Assistant { thinking, text }
                    if thinking.is_empty() && text.trim().is_empty()
            ) {
                continue;
            }
            items.push(item);
        }
    }
    items
}

/// Replaces the MCP-derived tools on the session with a freshly synchronized set.
///
/// Preserves custom/append system prompts when stored on `AgentSession`, falling
/// back to `split_system_prompt` only when an explicit non-default preamble or
/// `<addendum>` was rendered into `session.system_prompt`.
pub(super) fn sync_mcp_tools(
    session: &mut AgentSession,
    mcp_tools: Vec<Arc<dyn AgentTool>>,
) {
    sync_mcp_tools_with_policy(session, mcp_tools, mehh_coding_agent::McpDeferralPolicy::default());
}

pub(super) fn sync_mcp_tools_with_policy(
    session: &mut AgentSession,
    mcp_tools: Vec<Arc<dyn AgentTool>>,
    policy: mehh_coding_agent::McpDeferralPolicy,
) {
    // `AgentSession::sync_mcp_tools_with_policy` preserves the deferred catalog handle.
    // Carry explicit custom prompt overrides into its slots without freezing
    // the dynamic default preamble across `/reload`.
    if session.custom_system_prompt.is_none() && session.append_system_prompt.is_none() {
        let (preamble, addendum) = split_system_prompt(&session.system_prompt);
        if let Some(p) = preamble {
            if !mehh_coding_agent::system_prompt::is_default_preamble(&p) {
                session.custom_system_prompt = Some(p);
            }
        }
        session.append_system_prompt = addendum;
    }
    session.sync_mcp_tools_with_policy(mcp_tools, policy);
}

/// Lists session summaries from the active session directory merged with default sessions for `cwd`.
fn collect_session_candidates(
    cwd: &Path,
    active_dir: Option<&Path>,
) -> Vec<mehh_coding_agent::session::SessionSummary> {
    let mut candidates = active_dir
        .and_then(|d| mehh_coding_agent::session::list_sessions_in_dir(d).ok())
        .unwrap_or_default();
    if candidates.is_empty() {
        candidates = mehh_coding_agent::session::list_sessions(cwd).unwrap_or_default();
    } else if let Ok(cwd_list) = mehh_coding_agent::session::list_sessions(cwd) {
        let norm = |p: &Path| {
            mehh_tools::core::context::normalize_path_for_comparison(
                &mehh_tools::core::context::canonicalize_lossy(p),
            )
        };
        let mut seen: std::collections::HashSet<PathBuf> =
            candidates.iter().map(|c| norm(&c.path)).collect();
        for s in cwd_list {
            if seen.insert(norm(&s.path)) {
                candidates.push(s);
            }
        }
        candidates.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    }
    candidates
}

pub(super) fn list_session_candidates(
    session: &AgentSession,
) -> (Option<PathBuf>, Vec<mehh_coding_agent::session::SessionSummary>) {
    if session.no_session() {
        return (None, Vec::new());
    }
    let active_dir = session
        .session()
        .file_path()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let candidates = collect_session_candidates(&session.cwd, active_dir.as_deref());
    (active_dir, candidates)
}

pub(super) async fn list_session_candidates_async(
    session: &AgentSession,
) -> (Option<PathBuf>, Vec<mehh_coding_agent::session::SessionSummary>) {
    if session.no_session() {
        return (None, Vec::new());
    }
    let cwd = session.cwd.clone();
    let active_dir = session
        .session()
        .file_path()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let active_dir_bg = active_dir.clone();
    let candidates = tokio::task::spawn_blocking(move || {
        collect_session_candidates(&cwd, active_dir_bg.as_deref())
    })
    .await
    .unwrap_or_default();
    (active_dir, candidates)
}

/// Opens the session switcher modal with `+ New session` at the top and current session highlighted.
pub(super) async fn open_session_switcher(session: &AgentSession, state: &mut InteractiveState) {
    if session.no_session() {
        state.push_item(TranscriptItem::System("Session switching is disabled by --no-session.".into()));
        return;
    }
    state.invalidate_context_tokens();
    let mut items = vec![
        SelectItem::new("__action:new_session", "+ New session")
            .with_description("Start a fresh blank conversation")
            .with_label_color(state.theme.accent.clone()),
    ];
    let mut selected_idx = 0usize;
    let cur_id = session.session().session_id();
    let cur_path_norm = session.session().file_path().map(|p| {
        let canon = mehh_tools::core::context::canonicalize_lossy(p);
        mehh_tools::core::context::normalize_path_for_comparison(&canon)
    });
    let mut matched_current = false;

    let (_, mut sessions) = list_session_candidates_async(session).await;
    sessions.sort_by(|a, b| a.cwd.cmp(&b.cwd));
    for summary in &sessions {
        let sum_norm = mehh_tools::core::context::normalize_path_for_comparison(
            &mehh_tools::core::context::canonicalize_lossy(&summary.path),
        );
        let is_current = cur_path_norm
            .as_ref()
            .is_some_and(|p| p == &sum_norm)
            || summary.id == cur_id;
        if is_current {
            matched_current = true;
            selected_idx = items.len();
        }
        let base_label = summary
            .name
            .as_deref()
            .or(summary.first_prompt.as_deref())
            .map(|s| {
                let clean = mehh_tui::sanitize_terminal_text(s, false);
                mehh_tui::truncate_to_width(&clean, 50, "…", false)
            })
            .unwrap_or_else(|| summary.id.chars().take(12).collect());
        let label = if is_current {
            format!("{base_label} (current)")
        } else {
            base_label
        };
        let project = summary.cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("");
        let cost = summary.assistant_cost_micros.map(|v| format!("~${:.4}", v as f64 / 1e6))
            .unwrap_or_else(|| "cost n/a".into());
        let desc = format!("{} · {} · {} · {} entries · {} · {}",
            mehh_tui::truncate_to_width(&mehh_tui::sanitize_terminal_text(project,false), 16, "…", false),
            cost, summary.timestamp.chars().take(16).collect::<String>().replace('T'," "),
            summary.entry_count, summary.id.chars().take(8).collect::<String>(),
            summary.first_prompt.as_deref().unwrap_or(""));
        let mut item = SelectItem::new(
            summary.path.to_string_lossy().to_string(),
            label,
        )
        .with_description(mehh_tui::sanitize_terminal_text(&desc, false));
        if is_current {
            item = item.with_label_color(state.theme.accent.clone());
        }
        items.push(item);
    }
    if !matched_current {
        let short_id: String = cur_id.chars().take(8).collect();
        let name = session
            .session()
            .session_name()
            .unwrap_or_else(|| format!("session {short_id}"));
        items.insert(
            1,
            SelectItem::new("__action:current_session", format!("{name} (current)"))
                .with_description("Current active session (not yet saved to disk)")
                .with_label_color(state.theme.accent.clone()),
        );
        selected_idx = 1;
    }

    state.open_modal(Selector {
        kind: SelectorKind::Resume,
        list: select_list_preselected(items, 10, selected_idx),
        settings_list: None,
    });
}


/// Extract a one-based, complete fenced block without copying adjacent prose.
pub(crate) fn code_block(text: &str, index: usize) -> Option<&str> {
    let mut open: Option<(char, usize, usize)> = None;
    let mut count = 0;
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        let start = offset;
        offset += raw.len();
        let line = raw.trim_start_matches(' ');
        if raw.len() - line.len() > 3 || !line.starts_with(['`', '~']) {
            continue;
        }
        let marker = line.chars().next()?;
        let len = line.chars().take_while(|&ch| ch == marker).count();
        match open {
            Some((ch, min, from)) if marker == ch && len >= min && line[len..].trim().is_empty() => {
                count += 1;
                if count == index {
                    return Some(&text[from..start]);
                }
                open = None;
            }
            None if len >= 3 && (marker != '`' || !line[len..].contains('`')) => {
                open = Some((marker, len, offset));
            }
            _ => {}
        }
    }
    None
}

fn find_in_chat(items: &[TranscriptItem], query: &str) -> String {
    let needle = query.to_lowercase();
    let mut hits = Vec::new();
    let mut count = 0;
    // System rows include previous searches. Never surface hidden reasoning here.
    for item in items.iter().rev() {
        let (role, body) = match item {
            TranscriptItem::User(text) => ("You", text.as_str()),
            TranscriptItem::Assistant { text, .. } => ("MehhCat", text.as_str()),
            TranscriptItem::ToolCall { output_preview, .. } => {
                for line in output_preview.iter().rev() {
                    if line.to_lowercase().contains(&needle) {
                        count += 1;
                        if hits.len() < 6 {
                            hits.push(("Tool", line.as_str()));
                        }
                    }
                }
                continue;
            }
            _ => continue,
        };
        for line in body.lines().rev() {
            if line.to_lowercase().contains(&needle) {
                count += 1;
                if hits.len() < 6 {
                    hits.push((role, line));
                }
            }
        }
    }
    let mut out = format!("Find · {count} {}", if count == 1 { "match" } else { "matches" });
    if count > hits.len() {
        out.push_str(" · latest 6");
    }
    for (role, line) in hits {
        let clean = mehh_tui::sanitize_terminal_text(line.trim(), false);
        out.push_str(&format!("\n  {role}  {}", mehh_tui::truncate_to_width(&clean, 72, "…", false)));
    }
    out
}

pub(crate) fn inspect_command(input: &str, state: &mut InteractiveState) {
    let tab = match input.trim() {
        s if s.eq_ignore_ascii_case("/diff") => InspectorTab::Diff,
        s if s.eq_ignore_ascii_case("/inspect") => InspectorTab::Agents,
        _ => {
            state.push_item(TranscriptItem::System("Usage: /inspect or /diff".into()));
            return;
        }
    };
    let cmd = if tab == InspectorTab::Diff {
        "/diff"
    } else {
        "/inspect"
    };
    if state.has_tool_approval() {
        state.push_item(TranscriptItem::System(format!(
            "Resolve the pending tool approval before running {cmd}."
        )));
        return;
    }
    if state.selector.is_some() {
        state.push_item(TranscriptItem::System(format!(
            "Close the open panel before running {cmd}."
        )));
        return;
    }
    state.inspector.open(tab, None);
}

/// Formats active keyboard shortcuts from Keybindings for display.
pub fn format_hotkeys(keybindings: &Keybindings) -> String {
    let mut out = String::from("Keyboard Shortcuts:\n");
    let actions = [
        (TuiAction::Submit, "Submit prompt"),
        (TuiAction::Newline, "Insert newline"),
        (TuiAction::DeleteWordBackward, "Delete word backward"),
        (TuiAction::KillToEnd, "Kill to end of line"),
        (TuiAction::KillToStart, "Kill to start of line"),
        (TuiAction::Yank, "Yank killed text"),
        (TuiAction::Interrupt, "Cancel turn / Interrupt"),
        (TuiAction::ClearOrExit, "Exit interactive session"),
        (
            TuiAction::TabComplete,
            "Autocomplete slash commands / files",
        ),
        (TuiAction::ScrollUp, "Scroll up"),
        (TuiAction::ScrollDown, "Scroll down"),
        (TuiAction::ScrollBottom, "Jump to bottom"),
        (TuiAction::ToggleThinking, "Toggle thinking expansion"),
        (TuiAction::CycleModel, "Cycle scoped models"),
        (TuiAction::OpenInspector, "Inspect agents, files and changes"),
        (TuiAction::OpenJobs, "Inspect running jobs"),
        (TuiAction::ToggleSideRail, "Toggle live activity side rail"),
        (TuiAction::ToggleToolOutput, "Expand or fold tool previews and diffs"),
        (TuiAction::HistoryPrev, "Previous history item"),
        (TuiAction::HistoryNext, "Next history item"),
        (TuiAction::HistorySearch, "Reverse search history"),
        (TuiAction::Undo, "Undo"),
    ];

    for (action, desc) in actions {
        if let Some(keys) = keybindings.get_bindings(action) {
            if !keys.is_empty() {
                let keys_str = keys.join(", ");
                out.push_str(&format!("  {:<32} {}\n", keys_str, desc));
            }
        }
    }
    out.trim_end().to_string()
}

/// Dispatches interactive slash commands.
pub async fn handle_slash_command(
    input: &str,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    mcp_manager: Option<&mut McpManager>,
) -> SlashCommandOutcome {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return SlashCommandOutcome::NotACommand;
    }

    let mut parts = trimmed.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next();
    let rest = parts.collect::<Vec<_>>().join(" ");
    let full_arg = trimmed
        .strip_prefix(cmd)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match cmd.to_ascii_lowercase().as_str() {
        "/exit" | "/quit" => SlashCommandOutcome::Quit,
        "/sessions" | "/resume" | "/import" | "/export" if session.no_session() => {
            state.push_item(TranscriptItem::System(format!("{cmd} is disabled by --no-session.")));
            SlashCommandOutcome::Handled
        }
        "/clear" => {
            state.clear_items();
            state.reset_transcript_metadata();
            state.recompute_usage_totals(session);
            state.status = None;
            SlashCommandOutcome::Handled
        }
        "/help" => {
            let help_text = "\
Commands:
  Settings & Model:
    /settings [query | key value]  Open settings panel, filter, or set value
    /mode [mode]                   Pick permission mode (smart_approve / approve / auto / chat)
    /sandbox [subcommand]          Inspect or change sandbox policy, network, domains, and audit
    /model [model_id]              Switch active model (or open picker)
    /thinking [off|minimal|low|med|high|xhigh|max]
                                   Set thinking effort (or open picker)
    /theme [name]                  Pick color theme (or open live preview)
    /scoped-models [list]          Configure models for quick cycling

  Session & Branching:
    /new                           Start a fresh session
    /handoff [focus]               Start a clean child session with project context and progress
    /sessions (or /resume)         Switch session or start a new one
    /tree [entry_id] [--summarize] Browse and switch session branches
    /fork [entry_id]               Fork the session into a new one
    /clone                         Clone the current session
    /compact [instructions]        Summarize older session history
    /name [title]                  Set or view session display name
    /workflow                      Inspect workflow and tool limits
    /queue [cancel ID]             View or cancel queued input
    /session                       Show session info and context stats
    /export [path]                 Export session to a JSONL file
    /import <path>                 Import a JSONL session

  Tools, Auth & Queue:
    /tools                         List all active tools
    /undo [--preview|--force]      Preview or revert the last edit transaction
    /mcp [status|reconnect|resources]
                                   Inspect and manage MCP servers
    /connect [provider]            Connect a provider (OAuth, API key, or custom URL)
    /login [provider] [key]        Log in to a provider (OAuth or API key)
    /logout <provider>             Remove a stored provider credential
    /follow-up <text>              Queue a message for after the current turn
    /retry                         Retry the last prompt

  Transcript & App:
    /help                          Show this help message
    /hotkeys                       Show all keyboard shortcuts
    /jobs                          Inspect running shells and subagents
    /inspect                       Browse agents, files, diffs and session details
    /diff                          Review recorded changes in this transcript
    /rail or /sidebar [auto|on|off] Activity rail on wide screens (>= 120 cols)
    /copy [code N]                 Copy last reply or its Nth code block
    /find text                     Search chat and tool previews
    /reload                        Reload settings, skills, prompts, and theme
    /clear                         Clear terminal transcript
    /exit or /quit                 Exit interactive mode

Keybindings:
  Enter          Submit prompt (while busy: queue steering message)
  Shift+Enter    Insert newline (also Ctrl+J or Alt+Enter)
  Alt+Enter      Queue follow-up message while busy
  Ctrl+W         Delete word backward (Ctrl+K kill end, Ctrl+U kill start, Ctrl+Y yank)
  Ctrl+Z         Undo last edit
  Ctrl+T         Expand / collapse thinking block
  Alt+M          Cycle through scoped models (--models)
  Alt+I          Inspect agents and changes (Tab switch, Esc close)
  Alt+J          Manage running jobs
  Alt+O          Expand or fold tool groups and diffs
  Alt+L          Toggle live activity side rail (>= 120 cols)
  Ctrl+C         Interrupt the turn, clear the input, or exit on an empty prompt
  Esc            Interrupt the turn, clear the input, or close active picker
  Up / Down      Navigate history (Alt+P / Alt+N), Ctrl+R search, picker, or autocomplete";
            state.push_item(TranscriptItem::System(help_text.to_string()));
            SlashCommandOutcome::Handled
        }
        "/mode" => {
            use mehh_coding_agent::tool_inspection::PermissionMode;
            if let Some(mode_str) = full_arg {
                match mode_str.parse::<PermissionMode>() {
                    Ok(new_mode) => {
                        if new_mode == PermissionMode::Auto
                            && (!session.trusted || session.no_approve())
                        {
                            state.push_item(TranscriptItem::System(
                                "Cannot enable 'auto' permission mode in an untrusted or --no-approve session."
                                    .to_string(),
                            ));
                        } else {
                            session.set_permission_mode(new_mode).await;
                            state.push_item(TranscriptItem::System(format!(
                                "Permission mode set to: {} — {} (this session; use /settings to save default)",
                                permission_mode_label(new_mode),
                                permission_mode_description(new_mode)
                            )));
                        }
                    }
                    Err(e) => {
                        state.push_item(TranscriptItem::System(format!(
                            "{e} (or run /mode with no arguments to pick interactively)"
                        )));
                    }
                }
            } else {
                let current = session.inspection_manager.mode().await;
                let modes: Vec<PermissionMode> = if !session.trusted || session.no_approve() {
                    PERMISSION_MODES
                        .iter()
                        .copied()
                        .filter(|&m| m != PermissionMode::Auto)
                        .collect()
                } else {
                    PERMISSION_MODES.to_vec()
                };
                let selected_idx = modes
                    .iter()
                    .position(|&m| m == current)
                    .unwrap_or(0);
                let items: Vec<SelectItem> = modes
                    .iter()
                    .map(|&mode| {
                        let key = permission_mode_label(mode);
                        let label = if mode == current {
                            format!("{key} (current)")
                        } else {
                            key.to_string()
                        };
                        let mut item = SelectItem::new(key, label)
                            .with_description(permission_mode_description(mode));
                        if mode == PermissionMode::Auto {
                            item = item.with_label_color(state.theme.warning.clone());
                        } else if mode == current {
                            item = item.with_label_color(state.theme.accent.clone());
                        }
                        item
                    })
                    .collect();
                state.open_modal(Selector {
                    kind: SelectorKind::Mode,
                    list: select_list_preselected(items, 8, selected_idx),
                    settings_list: None,
                });
            }
            SlashCommandOutcome::Handled
        }
        "/sandbox" => {
            let sb_before = session.sandbox_mcp_state_snapshot();
            let parts: Vec<&str> = full_arg
                .map(|s| s.split_whitespace().collect())
                .unwrap_or_default();
            let subcmd = parts.first().map(|s| s.to_ascii_lowercase());
            let rest = parts.get(1..).unwrap_or(&[]);
            let mut msg = match (subcmd.as_deref(), rest) {
                (None, []) | (Some("status"), []) => format_sandbox_status(session).await,
                (Some("policy"), [val]) => match val.parse::<mehh_sandbox::SandboxPolicy>() {
                    Ok(policy) => match session.set_session_sandbox_policy(policy) {
                        Ok(()) => format!("Sandbox policy set to: {policy} (for this session)"),
                        Err(e) => e.to_string(),
                    },
                    Err(e) => e,
                },
                (Some("net" | "network"), [val]) => match val.parse::<mehh_sandbox::NetworkMode>() {
                    Ok(net) => match session.set_session_sandbox_network(net) {
                        Ok(()) => format!("Sandbox network mode set to: {net} (for this session)"),
                        Err(e) => e.to_string(),
                    },
                    Err(e) => e,
                },
                (Some("allow"), [dom]) => match session.allow_session_domain(dom) {
                    Ok(clean) => {
                        let net = session.sandbox_config_snapshot().network;
                        format!(
                            "Allowed egress domain for this session: {clean} (network mode: {net})"
                        )
                    }
                    Err(e) => e.to_string(),
                },
                (Some("deny"), [dom]) => {
                    let display_dom = mehh_sandbox::normalize_domain_pattern(dom)
                        .unwrap_or_else(|_| dom.to_string());
                    match session.deny_session_domain(dom) {
                        Ok(true) => format!("Denied egress domain for this session: {display_dom}"),
                        Ok(false) => format!("Domain was not in active allowlist: {display_dom}"),
                        Err(e) => e.to_string(),
                    }
                }
                (Some("strict"), [val]) => {
                    match settings_ui::parse_bool_toggle(
                        val,
                        &["on", "true", "yes", "1"],
                        &["off", "false", "no", "0"],
                        "on, off",
                    ) {
                        Ok(strict) => match session.set_session_sandbox_strict(strict) {
                            Ok(()) => format!(
                                "Sandbox strict mode set to: {} (for this session)",
                                if strict { "on" } else { "off" }
                            ),
                            Err(e) => e.to_string(),
                        },
                        Err(e) => e.to_string(),
                    }
                }
                (Some("backend"), [val]) => {
                    match val.parse::<mehh_sandbox::SandboxBackendPreference>() {
                        Ok(backend) => match session.set_session_sandbox_backend(backend) {
                            Ok(()) => format!(
                                "Sandbox backend set to: {backend} (for this session)"
                            ),
                            Err(e) => e.to_string(),
                        },
                        Err(e) => e,
                    }
                }
                (Some("audit"), []) => {
                    let stats = session.audit_log.stats_async().await;
                    let skip = stats.recent.len().saturating_sub(10);
                    let recent = &stats.recent[skip..];
                    let mut lines = vec![format!(
                        "Security Audit: {} events ({} blocked, {} violations, {} redacted){}",
                        stats.total_events,
                        stats.blocked_count,
                        stats.violation_count,
                        stats.redaction_count,
                        if stats.capped { " [log capped at 10 MiB]" } else { "" }
                    )];
                    if let Some(ref p) = stats.log_path {
                        lines.push(format!("Log file: {}", p.display()));
                    }
                    if recent.is_empty() {
                        lines.push("No audit entries recorded in this session yet.".to_string());
                    } else {
                        for entry in recent {
                            let safe_summary =
                                mehh_tui::sanitize_terminal_text(&entry.target_summary, false);
                            lines.push(format!(
                                "  [{:?}] {} ({}) — {} [policy={}, redacted={}]",
                                entry.decision,
                                entry.tool_name,
                                entry.tool_call_id,
                                safe_summary,
                                entry.sandbox_policy,
                                entry.secrets_redacted
                            ));
                        }
                    }
                    lines.join("\n")
                }
                _ => "Usage: /sandbox [status | policy <read-only|workspace-write|full-access> | net <off|allowlist|full> | allow <domain> | deny <domain> | strict <on|off> | backend <auto|native|none> | audit]".to_string(),
            };
            if session.sandbox_mcp_state_snapshot() != sb_before
                && mcp_manager
                    .as_deref()
                    .is_some_and(McpManager::has_sandbox_affected_servers)
            {
                state.queue_mcp_reconnect(
                    super::state::PendingMcpReconnect::Sandbox { announce: false },
                );
                msg.push_str("; reconnecting stdio MCP server(s) to apply sandbox change.");
            }
            state.push_item(TranscriptItem::System(msg));
            SlashCommandOutcome::Handled
        }
        "/new" => {
            session.shell_jobs().shutdown().await;
            match session.session_mut().new_session() {
                Ok(()) => {
                    finish_interactive_session_switch(session, state).await;
                    state.status = None;
                    super::state::sync_state_from_session(state, session);
                    state.push_item(TranscriptItem::System(format!(
                        "Started new session: {}",
                        session.session().session_id()
                    )));
                }
                Err(e) => state.push_item(TranscriptItem::System(format!(
                    "Failed to start a new session: {e}"
                ))),
            }
            SlashCommandOutcome::Handled
        }
        "/handoff" => {
            let note = full_arg
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let task_sections = session
                .trusted
                .then(|| session.compaction_handoff_options())
                .flatten();
            let seed = collect_handoff_seed_async(
                &session.cwd,
                session.trusted,
                note,
                task_sections,
            )
            .await;
            session.shell_jobs().shutdown().await;
            match session.session_mut().new_child_session() {
                Ok(()) => {
                    finish_interactive_session_switch(session, state).await;
                    let parent_ref = session
                        .session()
                        .header()
                        .parent_session
                        .clone()
                        .unwrap_or_default();
                    let append_res = match session.session_mut().prepare_append_entries(
                        std::iter::once(mehh_coding_agent::session::SessionEntryKind::CustomMessage {
                            custom_type: "handoff_seed".to_string(),
                            content: mehh_ai::UserContent::Text(seed),
                            display: Some(true),
                            details: None,
                        }),
                    ) {
                        Ok(prep) => {
                            session
                                .session_mut()
                                .execute_prepared_append_async(prep)
                                .await
                                .map(|_| ())
                        }
                        Err(e) => Err(e),
                    };
                    state.status = None;
                    super::state::sync_state_from_session(state, session);
                    if let Err(e) = append_res {
                        state.push_item(TranscriptItem::System(format!(
                            "Started handoff child session {}, but failed to persist seed: {e}",
                            session.session().session_id()
                        )));
                    } else {
                        state.push_item(TranscriptItem::System(format!(
                            "Handed off to clean child session {} (parent: {parent_ref})",
                            session.session().session_id()
                        )));
                    }
                }
                Err(e) => state.push_item(TranscriptItem::System(format!(
                    "Failed to start handoff child session: {e}"
                ))),
            }
            SlashCommandOutcome::Handled
        }
        "/compact" => {
            state.invalidate_context_tokens();
            // Use the suffix after the command itself. Searching for the first
            // argument inside the whole line also matches "/compact" when the
            // argument is e.g. "act", duplicating the first word.
            let custom_instructions = full_arg
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            SlashCommandOutcome::Compact(custom_instructions)
        }
        "/model" => {
            state.invalidate_autocomplete_caches();
            if !rest.trim().is_empty() {
                state.push_item(TranscriptItem::System(
                    "Usage: /model [model_id | refresh]".to_string(),
                ));
            } else if let Some(target) = arg {
                if target.eq_ignore_ascii_case("refresh") {
                    state.pending_model_refresh = Some("__all__".to_string());
                    state.pending_open_model_picker = true;
                    state.discovery_status =
                        Some("Refreshing models from connected providers...".to_string());
                } else {
                    apply_interactive_model_switch(target, session, state).await;
                }
            } else {
                open_model_selector(session, state);
            }
            SlashCommandOutcome::Handled
        }
        "/thinking" => {
            if !rest.trim().is_empty() {
                state.push_item(TranscriptItem::System(
                    "Usage: /thinking [off|minimal|low|medium|high|xhigh|max]".to_string(),
                ));
                return SlashCommandOutcome::Handled;
            }
            let profile = mehh_ai::model_thinking_profile(&session.model);
            let supported_labels = || -> String {
                profile
                    .levels
                    .iter()
                    .copied()
                    .map(thinking_level_label)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            if let Some(level_str) = arg {
                if let Some(level) = parse_thinking_level_str(level_str) {
                    if !profile.supported && level != ThinkingLevel::Off {
                        state.push_item(TranscriptItem::System(format!(
                            "Model '{}' does not support extended thinking.",
                            session.model.id
                        )));
                    } else if profile.supported
                        && level == ThinkingLevel::Off
                        && !profile.can_disable
                    {
                        state.push_item(TranscriptItem::System(format!(
                            "Model '{}' requires thinking and cannot be disabled.",
                            session.model.id
                        )));
                    } else if profile.supported
                        && level != ThinkingLevel::Off
                        && !session.model.provider.eq_ignore_ascii_case("faux")
                        && !profile.levels.contains(&level)
                    {
                        state.push_item(TranscriptItem::System(format!(
                            "Model '{}' does not support thinking level '{}'. Supported: {}.",
                            session.model.id,
                            thinking_level_label(level),
                            supported_labels()
                        )));
                    } else {
                        set_session_thinking_level(session, level);
                        let effective = session
                            .effective_thinking_level()
                            .unwrap_or(ThinkingLevel::Off);
                        let msg = if effective == ThinkingLevel::Off {
                            "Thinking disabled (this session; use /settings to save default)"
                                .to_string()
                        } else {
                            format!(
                                "Thinking set to {} (this session; use /settings to save default)",
                                thinking_level_label(effective)
                            )
                        };
                        state.push_item(TranscriptItem::System(msg));
                    }
                } else {
                    let choices = if profile.supported && !profile.levels.is_empty() {
                        supported_labels()
                    } else {
                        "off, minimal, low, medium, high, xhigh, max".to_string()
                    };
                    state.push_item(TranscriptItem::System(format!(
                        "Unknown thinking level: '{level_str}'. Choose from: {choices}"
                    )));
                }
            } else if !profile.supported {
                state.push_item(TranscriptItem::System(format!(
                    "Model '{}' does not support extended thinking.",
                    session.model.id
                )));
            } else {
                let current = session
                    .effective_thinking_level()
                    .unwrap_or(ThinkingLevel::Off);
                let levels = thinking_levels_for_model(&session.model, current);
                let selected_idx = levels.iter().position(|&l| l == current).unwrap_or(0);
                let items: Vec<SelectItem> = levels
                    .iter()
                    .map(|&lvl| {
                        let key = thinking_level_label(lvl);
                        let is_current = lvl == current;
                        let label = if is_current {
                            format!("{key} (current)")
                        } else {
                            key.to_string()
                        };
                        let mut item = SelectItem::new(key, label)
                            .with_description(thinking_level_description(lvl));
                        if is_current {
                            item = item.with_label_color(state.theme.accent.clone());
                        }
                        item
                    })
                    .collect();
                state.open_modal(Selector {
                    kind: SelectorKind::Thinking,
                    list: select_list_preselected(items, 8, selected_idx),
                    settings_list: None,
                });
            }
            SlashCommandOutcome::Handled
        }
        "/theme" => {
            match full_arg {
                Some(name) => {
                    let msg = apply_theme_choice(name, session, state).await;
                    state.push_item(TranscriptItem::System(msg));
                }
                None => {
                    if state.has_tool_approval() {
                        return SlashCommandOutcome::Handled;
                    }
                    state.theme_preview_restore = Some(state.theme.clone());
                    let active_name = session
                        .settings
                        .theme
                        .clone()
                        .unwrap_or_else(|| state.theme.name.clone());
                    let themes = available_themes_cached_async(state, &active_name).await;
                    let selected_idx = themes
                        .iter()
                        .position(|t| t.eq_ignore_ascii_case(&active_name))
                        .or_else(|| {
                            themes
                                .iter()
                                .position(|t| t.eq_ignore_ascii_case(&state.theme.name))
                        })
                        .unwrap_or(0);
                    let items: Vec<SelectItem> = themes
                        .iter()
                        .enumerate()
                        .map(|(idx, name)| {
                            let is_current = idx == selected_idx;
                            let label = if is_current {
                                format!("{name} (current)")
                            } else {
                                name.clone()
                            };
                            let mut item = SelectItem::new(name.clone(), label)
                                .with_description(theme_description(name));
                            if is_current {
                                item = item.with_label_color(state.theme.accent.clone());
                            }
                            item
                        })
                        .collect();
                    state.open_modal(Selector {
                        kind: SelectorKind::Theme,
                        list: select_list_preselected(items, 8, selected_idx),
                        settings_list: None,
                    });
                }
            }
            SlashCommandOutcome::Handled
        }
        "/settings" => {
            if state.is_busy {
                state.push_item(TranscriptItem::System(
                    "Cannot change settings while a turn is running.".to_string(),
                ));
                return SlashCommandOutcome::Handled;
            }
            let snapshot = effective_settings_snapshot(session).await;
            let allow_auto_mode = session.trusted && !session.no_approve();
            let theme_name = snapshot.theme.as_deref().unwrap_or("dark").to_string();
            let themes = available_themes_cached_async(state, &theme_name).await;
            if let Some(first) = arg {
                let value_part = rest.trim();
                if value_part.is_empty() {
                    let mut sl =
                        build_settings_list_with_themes(&snapshot, Some(&themes), allow_auto_mode);
                    let mut list = SelectList::new(settings_selector_items_from_list(&sl), 8);
                    list.set_filter(first);
                    sl.set_filter(first);
                    state.open_modal(Selector {
                        kind: SelectorKind::Settings,
                        list,
                        settings_list: Some(sl),
                    });
                } else {
                    let sb_before = session.sandbox_mcp_state_snapshot();
                    match apply_setting_value(first, value_part, session, state).await {
                        Ok((key, summary)) => {
                            if session.sandbox_mcp_state_snapshot() != sb_before {
                                state.queue_mcp_reconnect(
                                    super::state::PendingMcpReconnect::Sandbox {
                                        announce: true,
                                    },
                                );
                            }
                            let msg = match persist_settings_keys_async(
                                session.settings.clone(),
                                vec![key],
                                state.settings_file.clone(),
                            )
                            .await
                            {
                                Ok(()) => format!("Saved: {summary}"),
                                Err(e) => format!("{summary} (saving settings failed: {e})"),
                            };
                            state.push_item(TranscriptItem::System(msg));
                        }
                        Err(e) => {
                            state.push_item(TranscriptItem::System(e.to_string()));
                        }
                    }
                }
            } else {
                let sl =
                    build_settings_list_with_themes(&snapshot, Some(&themes), allow_auto_mode);
                let items = settings_selector_items_from_list(&sl);
                state.open_modal(Selector {
                    kind: SelectorKind::Settings,
                    list: SelectList::new(items, 8),
                    settings_list: Some(sl),
                });
            }
            SlashCommandOutcome::Handled
        }
        "/tools" => {
            let tool_names: Vec<&str> = session.tools().iter().map(|t| t.name()).collect();
            let deferred_cat_len = session.deferred_catalog().map_or(0, |cat| cat.len());
            let summary = if tool_names.is_empty() && deferred_cat_len == 0 {
                "No active tools.".to_string()
            } else {
                let mut msg = format!(
                    "Active tools ({}): {}",
                    tool_names.len(),
                    tool_names.join(", ")
                );
                if deferred_cat_len > 0 {
                    msg.push_str(&format!(
                        " (+{deferred_cat_len} deferred MCP tools via tool_search)"
                    ));
                }
                msg
            };
            state.push_item(TranscriptItem::System(summary));
            SlashCommandOutcome::Handled
        }
        "/undo" => {
            if state.is_busy {
                state.push_item(TranscriptItem::System(
                    "Cannot run /undo while a turn is running.".to_string(),
                ));
                return SlashCommandOutcome::Handled;
            }
            if session.inspection_manager.mode().await
                == mehh_coding_agent::tool_inspection::PermissionMode::Chat
            {
                state.push_item(TranscriptItem::System(
                    "Cannot run /undo in chat (read-only) mode. Switch mode with /mode first."
                        .to_string(),
                ));
                return SlashCommandOutcome::Handled;
            }
            if session.sandbox_config_snapshot().policy == mehh_sandbox::SandboxPolicy::ReadOnly {
                state.push_item(TranscriptItem::System(
                    "Cannot run /undo while sandbox policy is read-only.".to_string(),
                ));
                return SlashCommandOutcome::Handled;
            }
            if !session.trusted || session.no_approve() {
                state.push_item(TranscriptItem::System(
                    "Cannot run /undo in an untrusted or --no-approve workspace.".to_string(),
                ));
                return SlashCommandOutcome::Handled;
            }
            let force = match full_arg {
                Some("--preview") => {
                    let message = match session.preview_last_edit().await {
                        Ok(None) => "No edit transaction in this session.".to_string(),
                        Ok(Some(preview)) => {
                            let paths = preview.paths.iter().map(|p| mehh_tui::sanitize_terminal_text(&p.to_string_lossy(), false)).collect::<Vec<_>>().join("\n");
                            let status = if preview.has_drift { "External changes detected" } else { "No drift detected" };
                            format!("Last edit #{} · {status}\n{paths}\nShell effects are outside undo. No changes made.", preview.id)
                        }
                        Err(e) => format!("Cannot preview undo: {}", mehh_tui::sanitize_terminal_text(&e, false)),
                    };
                    state.push_item(TranscriptItem::System(message));
                    return SlashCommandOutcome::Handled;
                }
                None => false,
                Some("--force") => true,
                Some(_) => {
                    state.push_item(TranscriptItem::System("Usage: /undo [--preview|--force]".to_string()));
                    return SlashCommandOutcome::Handled;
                }
            };
            match session.undo_last_edit(force).await {
                Ok(report) => {
                    let paths: Vec<String> = report
                        .files_reverted
                        .iter()
                        .map(|p| mehh_tools::core::context::display_relative_path(p, &session.cwd))
                        .collect();
                    let msg = if paths.is_empty() {
                        format!(
                            "Reverted transaction #{} ({}): {} file(s).",
                            report.id,
                            report.summary,
                            report.files_reverted.len()
                        )
                    } else {
                        format!(
                            "Reverted transaction #{} ({}): {} file(s) [{}].",
                            report.id,
                            report.summary,
                            report.files_reverted.len(),
                            paths.join(", ")
                        )
                    };
                    state.push_item(TranscriptItem::System(msg));
                }
                Err(err) => {
                    let mut msg = format!("Failed to undo last edit: {err}");
                    if !force && err.contains("force=true") {
                        msg.push_str("\nTip: run /undo --force to override external drift.");
                    }
                    state.push_item(TranscriptItem::System(msg));
                }
            }
            SlashCommandOutcome::Handled
        }
        "/mcp" => {
            let sub = arg.map(|s| s.to_ascii_lowercase());
            match sub.as_deref() {
                None | Some("status") => {
                    if state.mcp_summaries.is_empty() {
                        state.push_item(TranscriptItem::System(
                            "No MCP servers configured or connected.".to_string(),
                        ));
                    } else {
                        let mut out = String::from("MCP Servers:\n");
                        for s in &state.mcp_summaries {
                            if let Some(ref err) = s.error {
                                out.push_str(&format!("  - {}: error: {}\n", s.server, err));
                            } else {
                                out.push_str(&format!(
                                    "  - {}: {} tools connected\n",
                                    s.server, s.tool_count
                                ));
                            }
                        }
                        state.push_item(TranscriptItem::System(out.trim_end().to_string()));
                    }
                }
                Some("reconnect") => {
                    let name = rest.trim().to_string();
                    match mcp_manager {
                        None => state.push_item(TranscriptItem::System(
                            "MCP is not enabled for this session.".to_string(),
                        )),
                        Some(_) => {
                            let target = (!name.is_empty()).then_some(name);
                            return SlashCommandOutcome::StartMcpReconnect(target);
                        }
                    }
                }
                Some("resources") => match mcp_manager {
                    None => state.push_item(TranscriptItem::System(
                        "MCP is not enabled for this session.".to_string(),
                    )),
                    Some(_) => return SlashCommandOutcome::StartMcpResources,
                },
                Some(other) => {
                    let hint = mehh_tui::suggest_closest(other, &["status", "reconnect", "resources"])
                        .map(|best| format!(" Did you mean '{best}'?"))
                        .unwrap_or_default();
                    state.push_item(TranscriptItem::System(format!(
                        "Unknown /mcp subcommand: '{other}'.{hint} Use status, reconnect or resources."
                    )));
                }
            }
            SlashCommandOutcome::Handled
        }
        "/tree" => {
            match arg {
                Some(arg_str) => {
                    let parts = full_arg.unwrap_or(arg_str).split_whitespace();
                    let mut entry_id = None;
                    let mut summarize = false;
                    for p in parts {
                        if p == "--summarize" || p == "-s" {
                            summarize = true;
                        } else if entry_id.is_none() {
                            entry_id = Some(p);
                        }
                    }
                    if let Some(id) = entry_id {
                        if summarize {
                            return SlashCommandOutcome::StartTreeNavigate {
                                entry_id: id.to_string(),
                            };
                        }
                        match session.navigate_tree(id, false, None).await {
                            Ok(_) => {
                                finish_interactive_session_switch(session, state).await;
                                super::state::sync_state_from_session(state, session);
                                state.push_item(TranscriptItem::System(format!("Switched to branch at {id}")));
                            }
                            Err(e) => state.push_item(TranscriptItem::System(format!(
                                "Failed to switch branch: {e}"
                            ))),
                        }
                    } else {
                        state.push_item(TranscriptItem::System(
                            "Usage: /tree <entry-id> [--summarize]".to_string(),
                        ));
                    }
                }
                None => {
                    let tree = session.session().build_tree();
                    if tree.is_empty() {
                        state.push_item(TranscriptItem::System("Session tree is empty.".to_string()));
                    } else {
                        let selected_idx =
                            tree.iter().position(|node| node.is_active).unwrap_or(0);
                        let items: Vec<SelectItem> = tree
                            .iter()
                            .map(|node| {
                                let indent = "  ".repeat(node.depth);
                                let marker = if node.is_active { "*" } else { " " };
                                let clean_label =
                                    mehh_tui::sanitize_terminal_text(&node.label, false);
                                SelectItem::new(
                                    node.entry_id.clone(),
                                    format!("{indent}{marker}{clean_label}"),
                                )
                                .with_description(node.timestamp.clone())
                            })
                            .collect();
                        state.open_modal(Selector {
                            kind: SelectorKind::Tree,
                            list: select_list_preselected(items, 10, selected_idx),
                            settings_list: None,
                        });
                    }
                }
            }
            SlashCommandOutcome::Handled
        }
        "/fork" => {
            let target = arg.filter(|id| !id.trim().is_empty());
            // An unknown entry id would fork into a session with a dangling leaf,
            // so it is rejected before the active session is replaced.
            let unknown_target = target.filter(|id| {
                !session
                    .session()
                    .build_tree()
                    .iter()
                    .any(|node| node.entry_id == *id)
            });

            match (target, unknown_target) {
                (_, Some(id)) => {
                    state.push_item(TranscriptItem::System(format!(
                        "Unknown entry id: '{id}'. Use /tree to pick a branch."
                    )));
                }
                (target, None) => match session.session().fork_at_async(target).await {
                    Ok(new_session) => {
                        let new_id = new_session.session_id().to_string();
                        session.shell_jobs().shutdown().await;
                        session.session = new_session;
                        finish_interactive_session_switch(session, state).await;
                        super::state::sync_state_from_session(state, session);
                        state.push_item(TranscriptItem::System(format!(
                            "Forked session into {new_id}"
                        )));
                    }
                    Err(e) => state.push_item(TranscriptItem::System(format!(
                        "Failed to fork session: {e}"
                    ))),
                },
            }
            SlashCommandOutcome::Handled
        }
        "/clone" => {
            match session.session().clone_at_leaf_async().await {
                Ok(new_session) => {
                    let new_id = new_session.session_id().to_string();
                    session.shell_jobs().shutdown().await;
                    session.session = new_session;
                    finish_interactive_session_switch(session, state).await;
                    super::state::sync_state_from_session(state, session);
                    state.push_item(TranscriptItem::System(format!(
                        "Cloned session into {new_id}"
                    )));
                }
                Err(e) => state.push_item(TranscriptItem::System(format!(
                    "Failed to clone session: {e}"
                ))),
            }
            SlashCommandOutcome::Handled
        }
        "/connect" => {
            state.invalidate_autocomplete_caches();
            if !rest.trim().is_empty() {
                state.push_item(TranscriptItem::System(
                    "Usage: /connect [provider]".to_string(),
                ));
            } else if let Some(provider) = arg {
                open_connect_for_provider(provider, session, state);
            } else {
                open_connect_provider_selector(session, state);
            }
            SlashCommandOutcome::Handled
        }
        "/sessions" | "/resume" => {
            if let Some(spec) = full_arg {
                let trimmed = spec.trim();
                let (active_dir, candidates) = list_session_candidates_async(session).await;
                let lower = trimmed.to_ascii_lowercase();
                let target_path = mehh_coding_agent::exact_session_path(&candidates, trimmed)
                    .map_err(|e| e.to_string())
                    .and_then(|exact| {
                        if let Some(path) = exact {
                            return Ok(path);
                        }
                        let prefixed: Vec<_> = candidates
                            .iter()
                            .filter(|s| s.id.to_ascii_lowercase().starts_with(&lower))
                            .collect();
                        match prefixed.len() {
                            1 => Ok(prefixed[0].path.clone()),
                            0 => Ok(PathBuf::from(trimmed)),
                            n => Err(format!(
                                "Session id '{trimmed}' is ambiguous ({n} sessions match)"
                            )),
                        }
                    });
                match target_path {
                    Err(msg) => {
                        state.push_item(TranscriptItem::System(msg));
                    }
                    Ok(path) => {
                        match SessionManager::open_session_checked_async(
                            &path,
                            &session.cwd,
                            active_dir.as_deref(),
                            &session.path_policy(),
                        )
                        .await
                        {
                            Ok(new_session) => {
                                let id = new_session.session_id().to_string();
                                session.shell_jobs().shutdown().await;
                                session.session = new_session;
                                finish_interactive_session_switch(session, state).await;
                                super::state::sync_state_from_session(state, session);
                                state.push_item(TranscriptItem::System(format!(
                                    "Resumed session {id}"
                                )));
                            }
                            Err(e) => {
                                state.push_item(TranscriptItem::System(format!(
                                    "Failed to resume session: {e}"
                                )));
                            }
                        }
                    }
                }
            } else {
                open_session_switcher(session, state).await;
            }
            SlashCommandOutcome::Handled
        }
        "/login" => {
            match arg {
                Some(provider) => {
                    let api_key = full_arg
                        .and_then(|fa| fa.strip_prefix(provider))
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(key) = api_key {
                        match perform_login(provider, Some(key), state.auth_file.as_deref()).await {
                            Ok(msg) => {
                                match refresh_session_api_key(
                                    session,
                                    provider,
                                    state.auth_file.as_deref(),
                                )
                                .await
                                {
                                    Ok(()) => state.push_item(TranscriptItem::System(msg)),
                                    Err(e) => state.push_item(TranscriptItem::System(format!(
                                        "{msg} (could not refresh the session key: {e})"
                                    ))),
                                }
                                refresh_connected_state(session, state);
                                state.pending_model_refresh =
                                    Some(provider.trim().to_ascii_lowercase());
                            }
                            Err(e) => state.push_item(TranscriptItem::System(format!("Login failed: {e}"))),
                        }
                        SlashCommandOutcome::Handled
                    } else if mehh_coding_agent::auth::oauth_kind_for_provider(provider).is_some() {
                        SlashCommandOutcome::StartOAuthLogin(provider.to_string())
                    } else {
                        let prov_lower = provider.trim().to_ascii_lowercase();
                        let (reg, warn) = load_interactive_registry(state);
                        if let Some(w) = warn {
                            state.push_item(TranscriptItem::System(w));
                        }
                        let known_provider = mehh_ai::find_provider_spec(&prov_lower).is_some()
                            || reg
                                .provider_configs()
                                .keys()
                                .any(|p| p.eq_ignore_ascii_case(&prov_lower))
                            || reg
                                .models()
                                .iter()
                                .any(|m| m.provider.eq_ignore_ascii_case(&prov_lower));
                        if !known_provider {
                            let mut provider_candidates: Vec<&str> =
                                mehh_ai::KNOWN_PROVIDERS.iter().map(|s| s.id).collect();
                            for k in reg.provider_configs().keys() {
                                provider_candidates.push(k.as_str());
                            }
                            for m in reg.models() {
                                provider_candidates.push(m.provider.as_str());
                            }
                            let hint = mehh_tui::suggest_closest(&prov_lower, &provider_candidates)
                                .map(|best| format!(" Did you mean '{best}'?"))
                                .unwrap_or_default();
                            state.push_item(TranscriptItem::System(format!(
                                "Unknown provider '{provider}'.{hint} Use /connect to pick a provider or register a custom endpoint."
                            )));
                        } else if !state.has_tool_approval() {
                            let display = mehh_ai::find_provider_spec(&prov_lower)
                                .map(|s| s.display_name.to_string())
                                .unwrap_or_else(|| prov_lower.clone());
                            state.connect_input = Some(crate::ConnectInputState {
                                kind: crate::ConnectInputKind::ApiKey {
                                    provider: prov_lower,
                                    display_name: display,
                                },
                                value: String::new(),
                                masked: true,
                                error: None,
                            });
                            state.open_modal(Selector {
                                kind: SelectorKind::ConnectInput,
                                list: SelectList::new(Vec::new(), 1),
                                settings_list: None,
                            });
                        }
                        SlashCommandOutcome::Handled
                    }
                }
                None => {
                    open_connect_provider_selector(session, state);
                    SlashCommandOutcome::Handled
                }
            }
        }
        "/logout" => {
            if !rest.trim().is_empty() {
                state.push_item(TranscriptItem::System(
                    "Usage: /logout <provider>".to_string(),
                ));
            } else {
                match arg {
                    Some(provider) => disconnect_provider(provider, session, state).await,
                    None => state.push_item(TranscriptItem::System(
                        "Usage: /logout <provider>".to_string(),
                    )),
                }
            }
            SlashCommandOutcome::Handled
        }
        "/follow-up" => {
            let text = full_arg.unwrap_or_default().trim();
            let peeled = super::state::peel_follow_up_prefixes(text);
            if text.is_empty() {
                state.push_item(TranscriptItem::System(
                    "Usage: /follow-up <text>".to_string(),
                ));
            } else if super::events::is_login_slash_command(peeled) {
                state.push_item(TranscriptItem::System(
                    "Cannot queue /login as a follow-up; run /login directly.".to_string(),
                ));
            } else if super::events::is_undo_slash_command(peeled) {
                state.push_item(TranscriptItem::System(
                    "Cannot queue /undo as a follow-up; run /undo directly.".to_string(),
                ));
            } else {
                match super::events::expand_session_input_with_files_async(session, text, true)
                    .await
                {
                    Ok((expanded_text, blocks)) => {
                        session.follow_up_with_blocks(expanded_text, blocks);
                        let label = super::events::format_queue_label(text, 0);
                        state.push_item(TranscriptItem::System(format!(
                            "Queued follow-up: {label}"
                        )));
                    }
                    Err(e) => {
                        state.push_item(TranscriptItem::System(format!(
                            "Failed to attach @file: {e}"
                        )));
                    }
                }
            }
            SlashCommandOutcome::Handled
        }
        "/retry" => SlashCommandOutcome::RetryLastPrompt,
        "/find" => {
            let result = match full_arg {
                Some(q) => find_in_chat(&state.items, q),
                None => "Usage: /find text".into(),
            };
            state.push_item(TranscriptItem::System(result));
            SlashCommandOutcome::Handled
        }
        "/copy" => {
            let messages = session.session().build_context_messages();
            let last_assistant = messages.iter().rev().find_map(|m| match m {
                Message::Assistant(a) => {
                    let t = a.text_content();
                    (!t.trim().is_empty()).then_some(t)
                }
                _ => None,
            });
            match last_assistant {
                Some(text) if !text.trim().is_empty() => {
                    let text = if let Some(spec) = full_arg {
                        let mut args = spec.split_whitespace();
                        let id = match (args.next(), args.next(), args.next()) {
                            (Some("code"), None, None) => Some(1),
                            (Some("code"), Some(n), None) => n.parse::<usize>().ok().filter(|i| *i > 0),
                            _ => None,
                        };
                        let Some(id) = id else {
                            state.push_item(TranscriptItem::System("Usage: /copy [code N]".into()));
                            return SlashCommandOutcome::Handled;
                        };
                        let Some(block) = code_block(&text, id).filter(|b| !b.trim().is_empty()) else {
                            state.push_item(TranscriptItem::System(format!("No complete, nonempty code block #{id}.")));
                            return SlashCommandOutcome::Handled;
                        };
                        block.to_owned()
                    } else {
                        text
                    };
                    match mehh_coding_agent::clipboard::copy_to_clipboard_async(text).await {
                        Ok(mehh_coding_agent::clipboard::ClipboardCopyOutcome::Platform) => {
                            state.push_item(TranscriptItem::System(
                                "Copied message to clipboard.".to_string(),
                            ));
                        }
                        Ok(mehh_coding_agent::clipboard::ClipboardCopyOutcome::Osc52(seq)) => {
                            state.pending_terminal_sequences.push_back(seq);
                            state.push_item(TranscriptItem::System(
                                "Copied message to clipboard (OSC 52).".to_string(),
                            ));
                        }
                        Err(err) => {
                            state.push_item(TranscriptItem::System(format!(
                                "Failed to copy to clipboard: {err}"
                            )));
                        }
                    }
                }
                _ => {
                    state.push_item(TranscriptItem::System(
                        "No assistant message to copy.".to_string(),
                    ));
                }
            }
            SlashCommandOutcome::Handled
        }
        "/name" => {
            match full_arg {
                Some(name) => {
                    let trimmed = name.trim().to_string();
                    match session
                        .session_mut()
                        .set_session_name_async(Some(&trimmed))
                        .await
                    {
                        Ok(()) => {
                            state.invalidate_autocomplete_caches();
                            state.push_item(TranscriptItem::System(format!(
                                "Set session name to '{trimmed}'"
                            )));
                        }
                        Err(e) => {
                            state.push_item(TranscriptItem::System(format!(
                                "Failed to set session name: {e}"
                            )));
                        }
                    }
                }
                None => {
                    if let Some(n) = session.session().session_name() {
                        state.push_item(TranscriptItem::System(format!("Session name: '{n}'")));
                    } else {
                        state.push_item(TranscriptItem::System(
                            "Session has no name set.".to_string(),
                        ));
                    }
                }
            }
            SlashCommandOutcome::Handled
        }
        "/jobs" => {
            let pasted = std::mem::take(&mut state.jobs.pasted);
            if full_arg.is_some() {
                state.push_item(TranscriptItem::System("Usage: /jobs".to_string()));
            } else if pasted {
                state.push_item(TranscriptItem::System(
                    "Pasted /jobs is ignored; type /jobs directly.".to_string(),
                ));
            } else if state.has_tool_approval() {
                state.push_item(TranscriptItem::System(
                    "Resolve the pending tool approval before running /jobs.".to_string(),
                ));
            } else {
                crate::jobs::open(state, session);
            }
            SlashCommandOutcome::Handled
        }
        "/workflow" => {
            let cfg = session.workflow_config();
            state.push_item(TranscriptItem::System(session.workflow_report()));
            let worker = mehh_ai::lock_recover(&session.lead_worker).worker_model.as_ref()
                .map(|model| format!("{}/{}", model.provider, model.id))
                .unwrap_or_else(|| "none".into());
            let limits = cfg.filter(|c| c.calls() > 0).map(|c| format!(
                " · review cap {} tokens · {}s per call",
                c.max_output_tokens_per_call.unwrap_or(1024), c.timeout_seconds.unwrap_or(30)
            )).unwrap_or_default();
            let tools = session.tools.iter().map(|tool| tool.name()).collect::<Vec<_>>().join(", ");
            let info = format!("Workflow {:?} · {:?} · {}/{}\nWorker {worker}{limits}\nSource {} · extra call cap {} · tools {}",
                session.workflow(), session.session_policy().profile, session.model().provider, session.model().id,
                if cfg.is_some() { "CLI + global" } else { "default" }, cfg.map_or(0, |c| c.calls()), tools);
            state.push_item(TranscriptItem::System(mehh_tui::sanitize_terminal_text(&info, true)));
            SlashCommandOutcome::Handled
        }
        "/queue" => {
            let pasted = std::mem::take(&mut state.jobs.pasted);
            if pasted {
                state.push_item(TranscriptItem::System(
                    "Pasted /queue is ignored; type /queue directly.".to_string(),
                ));
            } else {
                state.push_item(TranscriptItem::System(queue_command(session, full_arg)));
            }
            SlashCommandOutcome::Handled
        }
        "/session" => {
            let s = session.session();
            let entries_count = s.entries().len();
            let (msg_count, msg_tokens) = s.estimate_context_message_count_and_tokens();
            let prompt_tools_tokens = session.cached_prompt_and_tools_tokens;
            let tokens = msg_tokens.saturating_add(prompt_tools_tokens);
            let mut input: u64 = 0;
            let mut output: u64 = 0;
            let mut cache_read: u64 = 0;
            let mut cache_write: u64 = 0;
            for entry in s.active_path_entries() {
                let usage = match &entry.kind {
                    mehh_coding_agent::session::SessionEntryKind::Message {
                        message: mehh_ai::Message::Assistant(a),
                    } => Some(&a.usage),
                    mehh_coding_agent::session::SessionEntryKind::Usage { usage, .. } => Some(usage),
                    _ => None,
                };
                if let Some(u) = usage {
                    input = input.saturating_add(u.input);
                    output = output.saturating_add(u.output);
                    cache_read = cache_read.saturating_add(u.cache_read);
                    cache_write = cache_write.saturating_add(u.cache_write);
                }
            }
            let total_input = input.saturating_add(cache_read).saturating_add(cache_write);
            let hit_pct = if total_input == 0 {
                0.0
            } else {
                (cache_read as f64 / total_input as f64) * 100.0
            };
            let s_id = s.session_id();
            let s_file = s
                .file_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "in-memory".to_string());
            let m_id = &session.model().id;
            let m_prov = &session.model().provider;
            let thinking = session.effective_thinking_level();
            let savings = session.context_savings_snapshot();
            let savings_line = if savings.raw_bytes_produced > 0 {
                let saved = savings.saved_bytes();
                let pct = (saved as f64 / savings.raw_bytes_produced as f64) * 100.0;
                format!(
                    "\nContext Savings: {saved} / {} bytes ({pct:.1}% saved)",
                    savings.raw_bytes_produced
                )
            } else {
                String::new()
            };
            state.push_item(TranscriptItem::System(format!(
                "Session: {s_id}\nPath: {s_file}\nEntries: {entries_count} ({msg_count} active messages)\nEstimated Context Tokens: {tokens}\nTokens: {total_input} in / {output} out\nCache: {cache_read} read, {cache_write} write ({hit_pct:.1}% hit)\nModel: {m_prov}/{m_id}\nThinking Level: {thinking:?}{savings_line}\nDirect tests: {:?} | L1: {}",
                session.check_status(),
                match session.last_l1_passed() {
                    Some(true) => "Passed",
                    Some(false) => "Failed",
                    None => "No evidence",
                }
            )));
            if let Some(cost) = session.cost_snapshot() {
                let known = if cost.known_usd == 0.0 && cost.unpriced_calls > 0 {
                    "unknown".to_string()
                } else {
                    format!("${:.6}", cost.known_usd)
                };
                state.push_item(TranscriptItem::System(format!(
                    "Since opening this session · known {known} · unpriced calls {} · incomplete calls {}",
                    cost.unpriced_calls, cost.incomplete_calls
                )));
            }
            SlashCommandOutcome::Handled
        }
        "/hotkeys" => {
            state.push_item(TranscriptItem::System(format_hotkeys(&state.keybindings)));
            SlashCommandOutcome::Handled
        }
        "/inspect" | "/diff" => {
            let pasted = std::mem::take(&mut state.jobs.pasted);
            let cmd_label = if cmd.eq_ignore_ascii_case("/diff") {
                "/diff"
            } else {
                "/inspect"
            };
            if full_arg.is_some() {
                state.push_item(TranscriptItem::System("Usage: /inspect or /diff".into()));
            } else if pasted {
                state.push_item(TranscriptItem::System(format!(
                    "Pasted {cmd_label} is ignored; type {cmd_label} directly."
                )));
            } else {
                inspect_command(trimmed, state);
            }
            SlashCommandOutcome::Handled
        }
        "/rail" | "/sidebar" => {
            let normalized_arg = full_arg.map(str::to_ascii_lowercase);
            match normalized_arg.as_deref() {
                None => state.toggle_rail(),
                Some("auto" | "on" | "off") => {
                    let mode = normalized_arg.as_deref();
                    state.rail_pinned = mode == Some("on");
                    state.side_rail_visible = mode != Some("off");
                    state
                        .last_render_layout
                        .store(usize::MAX, std::sync::atomic::Ordering::Relaxed);
                }
                _ => {
                    state.push_item(TranscriptItem::System("Usage: /rail [auto|on|off]".into()));
                    return SlashCommandOutcome::Handled;
                }
            }
            let status = if state.rail_pinned {
                "Side rail pinned (120+ columns)."
            } else if state.side_rail_visible {
                "Side rail set to automatic."
            } else {
                "Side rail hidden."
            };
            state.push_item(TranscriptItem::System(status.to_string()));
            SlashCommandOutcome::Handled
        }
        "/reload" => {
            let sb_before = session.sandbox_mcp_state_snapshot();
            match session.reload_async().await {
                Ok(()) => {
                    state.theme_preview_cache.clear();
                    state.invalidate_autocomplete_caches();
                    let theme_name = session.settings.theme.clone();
                    let builtin_only = state.builtin_themes_only;
                    let theme = tokio::task::spawn_blocking(move || {
                        InteractiveState::load_theme(theme_name.as_deref(), builtin_only)
                    })
                    .await
                    .unwrap_or_default();
                    state.set_theme(theme);
                    refresh_connected_state(session, state);
                    let mut reload_msg =
                        "Reloaded settings, skills, and prompt templates.".to_string();
                    if let Some(mgr) = mcp_manager {
                        match mgr.reload_configs_from_disk().await {
                            Ok(has_servers) => {
                                state.mcp_summaries = mgr.summaries().to_vec();
                                sync_mcp_tools_with_policy(
                                    session,
                                    mgr.tools().to_vec(),
                                    mgr.deferral_policy(),
                                );
                                if has_servers {
                                    state.queue_mcp_reconnect(
                                        super::state::PendingMcpReconnect::FullReload,
                                    );
                                } else {
                                    state.cancel_active_mcp_reconnect();
                                }
                            }
                            Err(e) => {
                                reload_msg = format!(
                                    "Reloaded settings, skills, and prompt templates (MCP config reload failed: {e})"
                                );
                                if session.sandbox_mcp_state_snapshot() != sb_before
                                    && mgr.has_sandbox_affected_servers()
                                {
                                    state.queue_mcp_reconnect(
                                        super::state::PendingMcpReconnect::Sandbox {
                                            announce: true,
                                        },
                                    );
                                }
                            }
                        }
                    } else if state.mcp_connecting {
                        state.startup_mcp_reload_requested = true;
                    }
                    state.push_item(TranscriptItem::System(reload_msg));
                }
                Err(e) => {
                    state.push_item(TranscriptItem::System(format!(
                        "Failed to reload configuration: {e}"
                    )));
                }
            }
            SlashCommandOutcome::Handled
        }
        "/scoped-models" => {
            match full_arg {
                Some(arg_str) => {
                    let (reg, warn) = load_interactive_registry(state);
                    if let Some(w) = warn {
                        state.push_item(TranscriptItem::System(w));
                    }
                    let mut resolved = Vec::new();
                    let mut unknown = Vec::new();
                    for token in arg_str
                        .split(|c: char| c == ',' || c.is_whitespace())
                        .filter(|t| !t.is_empty())
                    {
                        if let Some(m) = reg.resolve_or_infer_known_family(token, None) {
                            resolved.push(m);
                        } else {
                            unknown.push(token);
                        }
                    }
                    if resolved.is_empty() && !unknown.is_empty() {
                        state.push_item(TranscriptItem::System(format!(
                            "No valid scoped models found; unknown model token(s): {} (keeping existing scoped models).",
                            unknown.join(", ")
                        )));
                    } else {
                        let count = resolved.len();
                        session.set_scoped_models(resolved);
                        let mut msg = format!("Configured {count} scoped models for cycling.");
                        if !unknown.is_empty() {
                            msg.push_str(&format!(
                                " Skipped unknown model token(s): {}.",
                                unknown.join(", ")
                            ));
                        }
                        state.push_item(TranscriptItem::System(msg));
                    }
                }
                None => {
                    let current = session.scoped_models();
                    if current.is_empty() {
                        state.push_item(TranscriptItem::System(
                            "No scoped models configured (cycles through all models).".to_string(),
                        ));
                    } else {
                        let names: Vec<String> = current
                            .iter()
                            .map(|m| format!("{}/{}", m.provider, m.id))
                            .collect();
                        state.push_item(TranscriptItem::System(format!(
                            "Scoped models:\n  {}",
                            names.join("\n  ")
                        )));
                    }
                }
            }
            SlashCommandOutcome::Handled
        }
        "/export" => {
            if session.inspection_manager.mode().await == mehh_coding_agent::tool_inspection::PermissionMode::Chat {
                state.push_item(TranscriptItem::System(
                    "Cannot run /export in chat (read-only) mode. Switch mode with /mode first."
                        .to_string(),
                ));
                return SlashCommandOutcome::Handled;
            }
            if !session.trusted || session.no_approve() {
                state.push_item(TranscriptItem::System(
                    "Cannot run /export in an untrusted or --no-approve workspace.".to_string(),
                ));
                return SlashCommandOutcome::Handled;
            }
            let write_policy = match mehh_tools::core::context::effective_write_path_policy(
                &session.cwd,
                &session.path_policy(),
                Some(&session.sandbox_config),
            ) {
                Ok(p) => p,
                Err(e) => {
                    state.push_item(TranscriptItem::System(format!(
                        "Failed to export session: {e}"
                    )));
                    return SlashCommandOutcome::Handled;
                }
            };
            let default_path =
                PathBuf::from(format!("session_{}.jsonl", session.session().session_id()));
            let raw_path = full_arg.map(PathBuf::from).unwrap_or(default_path);
            let out_path = if raw_path.is_absolute() {
                raw_path
            } else {
                session.cwd.join(raw_path)
            };
            if let Ok(meta) = std::fs::symlink_metadata(&out_path) {
                if mehh_coding_agent::skills::is_link_metadata(&meta) {
                    state.push_item(TranscriptItem::System(
                        "Failed to export session: refusing to write through a symlink".to_string(),
                    ));
                    return SlashCommandOutcome::Handled;
                }
            }
            let norm_out = mehh_tools::core::context::normalize_path_for_comparison(
                &mehh_tools::core::context::canonicalize_lossy(&out_path),
            );
            if let Err(e) = write_policy.validate(&out_path) {
                state.push_item(TranscriptItem::System(format!(
                    "Failed to export session: {e}"
                )));
                return SlashCommandOutcome::Handled;
            }
            if mehh_coding_agent::tool_inspection::is_protected_resolved_path(&norm_out.to_string_lossy()) {
                state.push_item(TranscriptItem::System(
                    "Failed to export session: target path points to a protected directory or credential file"
                        .to_string(),
                ));
                return SlashCommandOutcome::Handled;
            }
            match session.session().export_jsonl_async(&out_path).await {
                Ok(()) => {
                    state.push_item(TranscriptItem::System(format!(
                        "Exported session to {}",
                        out_path.display()
                    )));
                }
                Err(e) => {
                    state.push_item(TranscriptItem::System(format!(
                        "Failed to export session: {e}"
                    )));
                }
            }
            SlashCommandOutcome::Handled
        }
        "/import" => {
            match full_arg {
                Some(file_path_str) => {
                    let active_dir = session
                        .session()
                        .file_path()
                        .and_then(Path::parent)
                        .map(Path::to_path_buf);
                    let read_policy = session.path_policy();
                    match SessionManager::open_session_checked_async(
                        Path::new(file_path_str.trim()),
                        &session.cwd,
                        active_dir.as_deref(),
                        &read_policy,
                    )
                    .await
                    {
                        Ok(new_session) => {
                            let id = new_session.session_id().to_string();
                            let display_path = new_session
                                .file_path()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| file_path_str.trim().to_string());
                            session.shell_jobs().shutdown().await;
                            session.session = new_session;
                            finish_interactive_session_switch(session, state).await;
                            super::state::sync_state_from_session(state, session);
                            state.push_item(TranscriptItem::System(format!(
                                "Imported session {id} from {display_path}"
                            )));
                        }
                        Err(e) => {
                            state.push_item(TranscriptItem::System(format!(
                                "Failed to import session: {e}"
                            )));
                        }
                    }
                }
                None => {
                    state.push_item(TranscriptItem::System(
                        "Usage: /import <session_file.jsonl>".to_string(),
                    ));
                }
            }
            SlashCommandOutcome::Handled
        }
        _ => SlashCommandOutcome::NotACommand,
    }
}

fn read_handoff_file_bounded(cwd: &std::path::Path, rel: &str, max_bytes: usize, tail_only: bool) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let canon_cwd = std::fs::canonicalize(cwd).ok()?;
    let target = canon_cwd.join(rel);
    let meta = std::fs::symlink_metadata(&target).ok()?;
    if mehh_coding_agent::skills::is_link_metadata(&meta) || !meta.is_file() {
        return None;
    }
    let canon_target = std::fs::canonicalize(&target).ok()?;
    let norm_cwd = mehh_tools::core::context::normalize_path_for_comparison(&canon_cwd);
    let norm_target = mehh_tools::core::context::normalize_path_for_comparison(&canon_target);
    if !norm_target.starts_with(&norm_cwd) {
        return None;
    }
    let mut file = std::fs::File::open(&canon_target).ok()?;
    let len = file.metadata().ok()?.len() as usize;
    let mut buf = Vec::with_capacity(len.min(max_bytes));
    if tail_only && len > max_bytes {
        let start = (len - max_bytes) as u64;
        file.seek(SeekFrom::Start(start)).ok()?;
        file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
        if buf.contains(&0) {
            return None;
        }
        let lossy = String::from_utf8_lossy(&buf);
        let trimmed = lossy.split_once('\n').map(|(_, rest)| rest).unwrap_or(&lossy).trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    if buf.contains(&0) {
        return None;
    }
    let text = String::from_utf8_lossy(&buf);
    let clean = mehh_ai::strip_utf8_bom(&text).trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

pub(crate) async fn collect_handoff_seed_async(
    cwd: &std::path::Path,
    trusted: bool,
    note: Option<String>,
    task_sections: Option<String>,
) -> String {
    let mut sections = Vec::new();
    sections.push("# Session Handoff".to_string());
    if let Some(n) = note {
        sections.push(format!("## Handoff Note\n{n}"));
    }

    if !trusted {
        sections.push(
            "Workspace files and git status were omitted because this workspace is untrusted."
                .to_string(),
        );
        return sections.join("\n\n");
    }

    if let Some(ts) = task_sections.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        sections.push(ts);
    }

    let cwd_owned = cwd.to_path_buf();
    let files_fut = tokio::task::spawn_blocking(move || {
        let moim = read_handoff_file_bounded(&cwd_owned, ".mehh/MOIM.md", 8 * 1024, false);
        let features =
            read_handoff_file_bounded(&cwd_owned, ".mehh/features.json", 8 * 1024, false);
        let progress =
            read_handoff_file_bounded(&cwd_owned, ".mehh/progress.log", 4 * 1024, true);
        (moim, features, progress)
    });

    let git_cwd = cwd.to_path_buf();
    let git_fut = async move {
        let mut cmd = tokio::process::Command::new(mehh_coding_agent::trusted_git(&git_cwd)?);
        cmd.args(["--no-optional-locks", "-c", "core.fsmonitor=false", "status", "--porcelain"])
            .current_dir(&git_cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), cmd.output())
            .await
            .ok()?
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout);
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(mehh_ai::truncate_utf8_with_ellipsis(
            trimmed.to_string(),
            4 * 1024,
        ))
    };

    let (files_res, git_status) = tokio::join!(files_fut, git_fut);
    if let Ok((moim, features, progress)) = files_res {
        if let Some(m) = moim {
            sections.push(format!("## MOIM.md\n{m}"));
        }
        if let Some(f) = features {
            sections.push(format!("## .mehh/features.json\n```json\n{f}\n```"));
        }
        if let Some(p) = progress {
            sections.push(format!("## .mehh/progress.log (tail)\n{p}"));
        }
    }
    if let Some(g) = git_status {
        sections.push(format!("## git status --porcelain\n```\n{g}\n```"));
    }

    sections.join("\n\n")
}

pub(crate) async fn finish_interactive_session_switch(
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    if crate::jobs::is_open(state) {
        state.close_modal();
    }
    state.jobs.reset_session();
    state.invalidate_autocomplete_caches();
    let sb_before = session.sandbox_mcp_state_snapshot();
    session.finish_session_switch().await;
    if session.sandbox_mcp_state_snapshot() != sb_before {
        state.queue_mcp_reconnect(super::state::PendingMcpReconnect::Sandbox {
            announce: true,
        });
    }
}

