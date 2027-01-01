//! MehhCat welcome layout. Columns use terminal cells, including click targets.
use super::*;

const CAT: [&str; 6] = [
    "▄▄         ▄▄",
    "███▄     ▄███",
    "█████████████",
    "██ ▀███▀ ████",
    "█████▄███████",
    " ▀█████████▀ ",
];

// No idle poll loop. Each delay leads to a visible change, then the cat naps.
pub(crate) fn next_delay(state: &InteractiveState, editor: &Editor) -> Option<Duration> {
    if !show_welcome(state, editor) || !editor.is_empty() {
        return None;
    }
    [3200, 160, 3200, 240, 5200, 160, 9000]
        .get(state.cat_frame)
        .copied()
        .map(Duration::from_millis)
}

/// Keep the face five terminal cells wide so model and mode targets stay put.
pub(crate) fn face(state: &InteractiveState) -> (&'static str, &str) {
    let theme = &state.theme;
    if state.has_tool_approval() {
        return ("=O_O=", &theme.warning);
    }
    if state.is_busy {
        // Parallel tools may finish out of order. Stop at the current batch boundary.
        for item in state.items.iter().rev() {
            match item {
                TranscriptItem::ToolCall {
                    name, args_summary, status, is_error: false, ..
                } if !is_terminal_tool_status(status) => {
                    let tool = if name == "call_deferred_tool" {
                        args_summary.split_whitespace().next().unwrap_or_default()
                    } else {
                        name.as_str()
                    };
                    let face = match tool {
                        "read" | "ls" | "grep" | "find" | "analyze" | "web_search"
                        | "web_fetch" | "web_research" | "session_search" => "=o_o=",
                        "edit" | "write" | "apply_patch" | "undo_edit" => "=^u^=",
                        "subagent" => "=*w*=",
                        name if mehh_execpolicy::is_shell_tool(name) => "=-_-=",
                        _ => "=o.o=",
                    };
                    return (face, &theme.accent);
                }
                TranscriptItem::Subagent {
                    status, is_error: false, ..
                } if !is_terminal_tool_status(status) => return ("=*w*=", &theme.accent),
                TranscriptItem::Assistant { text, .. } if !text.is_empty() => {
                    return ("=o.O=", &theme.accent);
                }
                TranscriptItem::Assistant { .. } | TranscriptItem::User(_) => break,
                _ => {}
            }
        }
        ("=-w-=", &theme.accent)
    } else if state.last_turn_error.is_some() {
        ("=;w;=", &theme.error)
    } else if matches!(state.items.last(), Some(TranscriptItem::Assistant { text, .. }) if !text.is_empty())
    {
        ("=^w^=", &theme.success)
    } else {
        ("=.w.=", &theme.accent)
    }
}

pub(super) fn show_welcome(state: &InteractiveState, editor: &Editor) -> bool {
    state.items.is_empty()
        && !state.is_busy
        && editor.autocomplete.is_none()
        && state.selector.is_none()
        && editor.lines.len() == 1
}

pub(super) fn welcome(
    state: &InteractiveState,
    session: &AgentSession,
    width: usize,
    height: usize,
    no_provider: bool,
) -> Vec<RenderedLine> {
    let theme = &state.theme;
    let picker_open = state.selector.is_some();
    let wide = width >= 80 && !picker_open;
    let margin = 2 + width.saturating_sub(96) / 2;
    let body_width = width - margin;
    let card_width = body_width - margin;
    let details_width = card_width - 17 - if wide { 30 } else { 0 };
    let path = compact_path(&session.cwd, details_width);
    let path = mehh_tui::sanitize_terminal_text_cow(&path, false);
    let model = mehh_tui::sanitize_terminal_text_cow(&session.model.name, false);
    let provider = mehh_tui::sanitize_terminal_text_cow(&session.model.provider, false);
    let mut actions = [
        ("/connect", "Add provider", ClickAction::OpenConnectProvider),
        ("/model", "Switch model", ClickAction::OpenModelPicker),
        ("/sessions", "Resume work", ClickAction::OpenSessionSwitcher),
        ("/settings", "Preferences", ClickAction::OpenSettings),
        ("/help", "All commands", ClickAction::OpenHelp),
    ];
    if !no_provider {
        // Put resume first once setup is complete.
        actions.swap(0, 2);
    }
    let mut rows = Vec::new();
    let top = if picker_open {
        1
    } else {
        ((height - 12) / 3).clamp(1, 6)
    };
    for _ in 0..top {
        rows.push(RenderedLine::plain(String::new()));
    }
    let lead = " ".repeat(margin);
    for (i, pixels) in CAT.iter().enumerate() {
        let mut left = SpanLineBuilder::new();
        if !wide {
            left.push_plain(&lead);
        }
        match (state.cat_frame, i) {
            (3, 0) => left.push_styled(&theme.accent, "▄█         ▄▄"),
            (1 | 5 | 7, 3) => left.push_styled(&theme.accent, "██▄▄███▄▄████"),
            (7, 0) => {
                left.push_styled(&theme.accent, "▄▄   ");
                left.push_styled(&theme.success, "z Z");
                left.push_styled(&theme.accent, "   ▄▄");
            }
            _ => left.push_styled(&theme.accent, pixels),
        }
        left.push_plain("    ");
        match i {
            0 => {
                left.push_styled(&theme.text, "Mehhcode");
                left.push_styled(&theme.dim, concat!("  v", env!("CARGO_PKG_VERSION")));
            }
            2 if no_provider => {
                left.push_clickable(
                    &theme.warning,
                    "No provider connected",
                    ClickAction::OpenConnectProvider,
                );
            }
            2 => {
                left.push_clickable(&theme.text, &model, ClickAction::OpenModelPicker);
                if mehh_tui::visible_width(&model) + mehh_tui::visible_width(&provider) + 3
                    <= details_width
                {
                    left.push_styled(&theme.dim, &format!(" · {provider}"));
                }
            }
            3 => {
                left.push_styled(&theme.success, &format!("{:?}", session.workflow()));
                left.push_styled(&theme.dim, " · ");
                left.push_clickable_prestyled(
                    &permission_badge(effective_permission_mode(session), theme),
                    ClickAction::OpenModePicker,
                );
            }
            4 => {
                if let Some(branch) = &state.branch_label {
                    let clean = mehh_tui::sanitize_terminal_text_cow(branch, false);
                    let trimmed = clean.trim();
                    if !trimmed.is_empty() {
                        left.push_styled(
                            &theme.dim,
                            &truncate_to_width(&format!("git {trimmed}"), details_width, "…", false),
                        );
                    }
                }
            }
            5 => left.push_styled(&theme.muted, &path),
            _ => {}
        }
        if wide {
            let mut right = SpanLineBuilder::new();
            right.push_styled(&theme.border, "│   ");
            if i == 0 {
                right.push_styled(&theme.text, "Quick start");
            } else {
                let (command, hint, action) = &actions[i - 1];
                right.push_clickable(&theme.accent, command, action.clone());
                right.push_styled(
                    &theme.dim,
                    &format!("{:padding$}{hint}", "", padding = 11 - command.len()),
                );
            }
            right.push_plain(&" ".repeat(27usize.saturating_sub(right.col)));
            let mut built = left_right_rendered(left, right, card_width);
            let bg = surface_bg(theme);
            if !bg.is_empty() {
                built.text = paint_surface_row(&built.text, card_width, bg, theme.reset());
            }
            built.text = format!("{lead}{}", built.text);
            for (s, e, _) in &mut built.regions {
                *s += margin;
                *e += margin;
            }
            rows.push(built);
        } else {
            rows.push(left.finish(body_width));
        }
    }
    if !wide && !picker_open {
        rows.push(RenderedLine::plain(String::new()));
        let mut links = SpanLineBuilder::new();
        for (command, _, action) in actions {
            links.push_plain("  ");
            links.push_clickable(&theme.accent, command, action);
        }
        rows.push(links.finish(width));
    }
    rows
}
