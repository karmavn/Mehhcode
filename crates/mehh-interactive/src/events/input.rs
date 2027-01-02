use super::*;
use super::tasks::{cycle_active_setting_and_refresh, spawn_oauth_login, trigger_model_refresh};

pub(crate) fn build_scoped_approval_rule(
    tool_name: &str,
    args: &serde_json::Map<String, serde_json::Value>,
    cwd: &std::path::Path,
    persist: bool,
) -> Result<mehh_coding_agent::permissions::PermissionRule, String> {
    if mehh_execpolicy::is_shell_tool(tool_name) {
        let Some(cmd) = args.get("command").and_then(|v| v.as_str()) else {
            return Err("No rule saved: missing shell command".to_string());
        };
        if let Some(egress_kind) = mehh_coding_agent::tool_inspection::detect_outbound_egress_for_tool(tool_name, cmd) {
            return Err(format!(
                "No rule saved: outbound egress command ({egress_kind}) always requires approval"
            ));
        }
        let Some(prefix) = mehh_execpolicy::safe_rule_prefix_with_dialect(
            cmd,
            mehh_execpolicy::ShellDialect::for_tool(tool_name),
        ) else {
            return Err(
                "No rule saved: command is compound or too broad to allow safely".to_string(),
            );
        };
        return Ok(mehh_coding_agent::permissions::PermissionRule {
            tool_name: tool_name.to_ascii_lowercase(),
            arg_prefix: Some(prefix),
            path_glob: None,
            action: mehh_coding_agent::permissions::PermissionAction::AlwaysAllow,
        });
    }

    if tool_name.eq_ignore_ascii_case("web_fetch") {
        let Some(raw_url) = args.get("url").and_then(|v| v.as_str()) else {
            return Err("No rule saved: web_fetch requires a valid URL to scope the rule".to_string());
        };
        let parsed = mehh_ai::http_safety::normalize_and_validate_http_url(raw_url)
            .map_err(|e| format!("No rule saved: invalid URL for web_fetch rule: {e}"))?;
        let host = mehh_ai::http_safety::normalized_url_host(&parsed)
            .ok_or_else(|| "No rule saved: web_fetch URL has no host".to_string())?;
        let host_fmt = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let origin = format!("{}://{}{}", parsed.scheme(), host_fmt, port);
        return Ok(mehh_coding_agent::permissions::PermissionRule {
            tool_name: tool_name.to_ascii_lowercase(),
            arg_prefix: Some(origin),
            path_glob: None,
            action: mehh_coding_agent::permissions::PermissionAction::AlwaysAllow,
        });
    }

    if tool_name.eq_ignore_ascii_case("web_search")
        || tool_name.eq_ignore_ascii_case("web_research")
    {
        return Err(format!(
            "No rule saved: {tool_name} queries cannot be safely auto-scoped to Always Allow"
        ));
    }

    let lower = tool_name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "read" | "write" | "edit" | "ls" | "find" | "grep" | "analyze" | "undo_edit"
    ) {
        let raw_path = args
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .or_else(|| matches!(lower.as_str(), "ls" | "find" | "grep").then_some("."));
        let Some(raw_path) = raw_path else {
            return Err(format!(
                "No rule saved: multi-file or omitted-path '{tool_name}' cannot be scoped to a single rule"
            ));
        };
        let resolved = mehh_coding_agent::tool_inspection::resolve_existing_path(cwd, raw_path)
            .ok_or_else(|| format!("No rule saved: cannot resolve target path '{raw_path}'"))?;
        let resolved_text = resolved.to_string_lossy();
        let stripped_resolved = mehh_coding_agent::settings::strip_windows_verbatim_prefix(&resolved_text);
        let target_str = if persist {
            stripped_resolved.replace('\\', "/")
        } else {
            let cwd_resolved = mehh_coding_agent::tool_inspection::resolve_existing_path(cwd, "")
                .ok_or_else(|| "No rule saved: cannot resolve current working directory".to_string())?;
            let cwd_text = cwd_resolved.to_string_lossy();
            let stripped_cwd = mehh_coding_agent::settings::strip_windows_verbatim_prefix(&cwd_text);
            std::path::Path::new(stripped_resolved.as_ref())
                .strip_prefix(std::path::Path::new(stripped_cwd.as_ref()))
                .ok()
                .map(|rel| {
                    if rel.as_os_str().is_empty() {
                        ".".to_string()
                    } else {
                        rel.to_string_lossy().replace('\\', "/")
                    }
                })
                .unwrap_or_else(|| stripped_resolved.replace('\\', "/"))
        };
        let escaped_glob = mehh_coding_agent::permissions::escape_glob_literal(&target_str);
        return Ok(mehh_coding_agent::permissions::PermissionRule {
            tool_name: lower,
            arg_prefix: None,
            path_glob: Some(escaped_glob),
            action: mehh_coding_agent::permissions::PermissionAction::AlwaysAllow,
        });
    }

    Err(format!(
        "No rule saved: tool '{tool_name}' cannot be auto-scoped to a blanket Always Allow rule"
    ))
}

pub(crate) fn can_auto_scope_approval(
    tool_name: &str,
    args: &serde_json::Map<String, serde_json::Value>,
    cwd: &std::path::Path,
) -> bool {
    build_scoped_approval_rule(tool_name, args, cwd, false).is_ok()
}

pub(super) async fn apply_tool_approval_decision(
    decision: ToolApprovalDecision,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    if state.selector.take().is_some() {
        state.bump_modal_generation();
    }
    state.approval_first_rendered_at = None;
    state.denial_guidance = None;
    if let Some(pending) = state.pending_approval.take() {
        if pending.reply_tx.is_closed() {
            return;
        }
        if decision.allow && (decision.persist_rule || decision.session_rule) {
            match build_scoped_approval_rule(
                &pending.tool_name,
                &pending.args,
                &session.cwd,
                decision.persist_rule,
            ) {
                Err(msg) => {
                    state.push_item(TranscriptItem::System(msg));
                }
                Ok(rule) => {
                    let save_result = if decision.persist_rule {
                        session.inspection_manager.add_permission_rule(rule.clone()).await
                    } else {
                        session
                            .inspection_manager
                            .try_add_session_permission_rule(rule.clone())
                            .await
                    };
                    state.push_item(TranscriptItem::System(
                        permission_rule_status_message(
                            decision.persist_rule,
                            &pending.tool_name,
                            Some(&save_result),
                            Some(&rule),
                        ),
                    ));
                }
            }
        }
        let _ = pending.reply_tx.send(decision.allow);
    }
}

fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// Routes pasted text safely: into active `ConnectInput`, dropped when another modal/approval
/// blocks editor input, or inserted into `editor` otherwise. Returns true when a re-render is needed.
#[cfg(test)]
pub(crate) fn handle_interactive_paste(
    pasted: &str,
    session: &AgentSession,
    state: &mut InteractiveState,
    editor: &mut Editor,
) -> bool {
    handle_interactive_paste_with_tx(pasted, session, state, editor, None)
}

pub(crate) fn handle_interactive_paste_with_tx(
    pasted: &str,
    session: &AgentSession,
    state: &mut InteractiveState,
    editor: &mut Editor,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<AgentSignal>>,
) -> bool {
    if state.has_tool_approval() {
        if state.denial_guidance.is_some() && !pasted.is_empty() {
            state.push_item(TranscriptItem::System(
                "Paste is disabled in denial guidance; type a short instruction or press Esc."
                    .to_string(),
            ));
            return true;
        }
        return false;
    }
    if state.inspector.tab.is_some() && state.selector.is_none() {
        return false;
    }
    if state.selector.as_ref().map(|s| s.kind) == Some(SelectorKind::ConnectInput) {
        return handle_connect_input_paste(pasted, state);
    }
    if state.selector.is_some() {
        return false;
    }
    if pasted.is_empty() {
        return false;
    }
    state.jobs.pasted = true;
    editor.insert_text(pasted);
    super::super::commands::update_autocomplete_for_state(
        editor,
        session,
        state,
        agent_tx,
    );
    true
}

/// Formats copied OS file paths as `@"..."` (or `@'...'` when containing `"`) prompt tokens.
pub(crate) fn format_clipboard_file_tokens(paths: &[std::path::PathBuf]) -> String {
    let mut parts = Vec::with_capacity(paths.len());
    for path in paths {
        let s = path.to_string_lossy();
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
            continue;
        }
        if !trimmed.contains('"') {
            parts.push(format!("@\"{trimmed}\""));
        } else if !trimmed.contains('\'') {
            parts.push(format!("@'{trimmed}'"));
        } else {
            parts.push(format!("@{trimmed}"));
        }
    }
    parts.join(" ")
}

/// Applies typed clipboard content (text, PNG image, copied file paths, or empty) into the UI.
pub(crate) fn apply_clipboard_content_with_tx(
    content: mehh_coding_agent::clipboard::ClipboardContent,
    session: &AgentSession,
    state: &mut InteractiveState,
    editor: &mut Editor,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<AgentSignal>>,
) -> bool {
    if state.has_tool_approval() {
        if state.denial_guidance.is_some()
            && !matches!(
                content,
                mehh_coding_agent::clipboard::ClipboardContent::Empty
            )
        {
            state.push_item(TranscriptItem::System(
                "Paste is disabled in denial guidance; type a short instruction or press Esc."
                    .to_string(),
            ));
            return true;
        }
        return false;
    }
    if state.inspector.tab.is_some() && state.selector.is_none() {
        return false;
    }
    if state.selector.as_ref().map(|s| s.kind) == Some(SelectorKind::ConnectInput) {
        return match content {
            mehh_coding_agent::clipboard::ClipboardContent::Text(text) => {
                handle_connect_input_paste(&text, state)
            }
            _ => false,
        };
    }
    if state.selector.is_some() {
        return false;
    }
    match content {
        mehh_coding_agent::clipboard::ClipboardContent::Text(text) => {
            handle_interactive_paste_with_tx(&text, session, state, editor, agent_tx)
        }
        mehh_coding_agent::clipboard::ClipboardContent::ImagePng(png_bytes) => {
            match state.push_pasted_png(png_bytes) {
                Ok((count, bytes)) => {
                    let kb = bytes.div_ceil(1024);
                    let plural = if count == 1 { "" } else { "s" };
                    state.push_item(TranscriptItem::System(format!(
                        "Attached clipboard image ({kb} KB; {count} image{plural} staged). Press Enter to send."
                    )));
                }
                Err(err) => {
                    state.push_item(TranscriptItem::System(err));
                }
            }
            true
        }
        mehh_coding_agent::clipboard::ClipboardContent::Files(paths) => {
            let tokens = format_clipboard_file_tokens(&paths);
            if tokens.is_empty() {
                state.push_item(TranscriptItem::System("Clipboard is empty.".to_string()));
                return true;
            }
            let prefix = if editor.text().is_empty() || editor.text().ends_with(char::is_whitespace) {
                ""
            } else {
                " "
            };
            let inserted = format!("{prefix}{tokens}");
            editor.insert_text(&inserted);
            super::super::commands::update_autocomplete_for_state(
                editor,
                session,
                state,
                agent_tx,
            );
            true
        }
        mehh_coding_agent::clipboard::ClipboardContent::Empty => {
            state.push_item(TranscriptItem::System("Clipboard is empty.".to_string()));
            true
        }
    }
}

/// Returns the longest prefix of `s` that is at most `max_bytes` bytes long on a UTF-8 char boundary.
pub(crate) fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &s[..end]
}

/// Applies pasted text into the active `ConnectInput` modal without leaking secrets into `editor`.
pub(crate) fn handle_connect_input_paste(pasted: &str, state: &mut InteractiveState) -> bool {
    let Some(ref mut inp) = state.connect_input else {
        return false;
    };
    let clean: String = pasted
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace() && !is_invisible_format_char(*c))
        .collect();
    if clean.is_empty() {
        return false;
    }
    let remaining = MODAL_TEXT_MAX_BYTES.saturating_sub(inp.value.len());
    let clipped = truncate_utf8_bytes(&clean, remaining);
    if clipped.is_empty() {
        return false;
    }
    inp.value.push_str(clipped);
    inp.error = None;
    true
}

/// Handles keyboard input inside `SelectorKind::ConnectInput`.
pub(crate) async fn handle_connect_input_key(
    key_str: &str,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) {
    match key_str {
        "escape" => {
            state.connect_input = None;
            open_connect_provider_selector(session, state);
        }
        "backspace" => {
            if let Some(ref mut inp) = state.connect_input {
                inp.value.pop();
                inp.error = None;
            }
        }
        "ctrl+u" => {
            if let Some(ref mut inp) = state.connect_input {
                inp.value.clear();
                inp.error = None;
            }
        }
        "enter" => {
            if state.is_busy {
                let msg = "Cannot modify provider credentials while a turn is running.";
                if let Some(ref mut inp) = state.connect_input {
                    inp.error = Some(msg.to_string());
                }
                state.push_item(TranscriptItem::System(msg.to_string()));
                return;
            }
            let Some(inp) = state.connect_input.clone() else {
                if state.selector.take().is_some() {
                    state.bump_modal_generation();
                }
                return;
            };
            let val = inp.value.trim().to_string();
            match inp.kind {
                ConnectInputKind::ApiKey { provider, .. } => {
                    if val.is_empty() {
                        if let Some(ref mut cur) = state.connect_input {
                            cur.error = Some("API key must not be empty".to_string());
                        }
                        return;
                    }
                    match perform_login(&provider, Some(&val), state.auth_file.as_deref()).await {
                        Ok(msg) => {
                            let final_msg = match refresh_session_api_key(
                                session,
                                &provider,
                                state.auth_file.as_deref(),
                            )
                            .await
                            {
                                Ok(()) => msg,
                                Err(e) => {
                                    format!("{msg} (could not refresh the session key: {e})")
                                }
                            };
                            refresh_connected_state(session, state);
                            state.close_modal();
                            state.push_item(TranscriptItem::System(final_msg));
                            trigger_model_refresh(&provider, session, state, true, agent_tx).await;
                        }
                        Err(e) => {
                            if let Some(ref mut cur) = state.connect_input {
                                cur.error = Some(e.to_string());
                            }
                        }
                    }
                }
                ConnectInputKind::CustomProviderId => {
                    let id = val.to_ascii_lowercase();
                    if !mehh_coding_agent::models_config::is_valid_custom_provider_id(&id) {
                        if let Some(ref mut cur) = state.connect_input {
                            cur.error = Some(
                                "Use letters, digits, '-', '_', or '.' without leading/trailing '.' or '..' (e.g. ollama)".to_string(),
                            );
                        }
                        return;
                    }
                    state.connect_input = Some(ConnectInputState {
                        kind: ConnectInputKind::CustomBaseUrl { provider_id: id },
                        value: String::new(),
                        masked: false,
                        error: None,
                    });
                }
                ConnectInputKind::CustomBaseUrl { provider_id } => {
                    let parsed = match mehh_ai::normalize_and_validate_http_url(&val) {
                        Ok(u) => u,
                        Err(e) => {
                            if let Some(ref mut cur) = state.connect_input {
                                cur.error = Some(e);
                            }
                            return;
                        }
                    };
                    if let Err(e) =
                        mehh_ai::check_url_host_policy(mehh_ai::DnsPolicy::AllowPrivate, &parsed)
                    {
                        if let Some(ref mut cur) = state.connect_input {
                            cur.error = Some(e);
                        }
                        return;
                    }
                    let base_url = parsed.as_str().trim_end_matches('/').to_string();
                    state.connect_input = Some(ConnectInputState {
                        kind: ConnectInputKind::CustomApiKey {
                            provider_id,
                            base_url,
                        },
                        value: String::new(),
                        masked: true,
                        error: None,
                    });
                }
                ConnectInputKind::CustomApiKey {
                    provider_id,
                    base_url,
                } => {
                    let prev_cred = if !val.is_empty() {
                        let auth_path = state.auth_file.clone();
                        let pid = provider_id.clone();
                        tokio::task::spawn_blocking(move || {
                            mehh_coding_agent::auth::load_auth_entries(auth_path.as_deref())
                                .ok()
                                .and_then(|entries| {
                                    entries
                                        .into_iter()
                                        .find(|(k, _)| k.eq_ignore_ascii_case(&pid))
                                        .map(|(_, v)| v)
                                })
                        })
                        .await
                        .ok()
                        .flatten()
                    } else {
                        None
                    };
                    if !val.is_empty() {
                        if let Err(e) =
                            perform_login(&provider_id, Some(&val), state.auth_file.as_deref()).await
                        {
                            if let Some(ref mut cur) = state.connect_input {
                                cur.error = Some(format!("Failed to store API key: {e}"));
                            }
                            return;
                        }
                    }
                    if let Err(e) = mehh_coding_agent::models_config::upsert_custom_provider_async(
                        &provider_id,
                        &base_url,
                        None,
                        state.models_file.as_deref(),
                    )
                    .await
                    {
                        if !val.is_empty() {
                            if let Some(prev) = prev_cred {
                                let _ = mehh_coding_agent::auth::save_credential_async(
                                    &provider_id,
                                    &prev,
                                    state.auth_file.as_deref(),
                                )
                                .await;
                            } else {
                                let _ = mehh_coding_agent::auth::remove_credential_async(
                                    &provider_id,
                                    state.auth_file.as_deref(),
                                )
                                .await;
                            }
                        }
                        if let Some(ref mut cur) = state.connect_input {
                            cur.error = Some(format!("Failed to save provider config: {e}"));
                        }
                        return;
                    }
                    let mut warning = None;
                    if !val.is_empty() {
                        if let Err(e) = refresh_session_api_key(
                            session,
                            &provider_id,
                            state.auth_file.as_deref(),
                        )
                        .await
                        {
                            warning = Some(format!(
                                "Saved key for {provider_id}, but could not refresh session key: {e}"
                            ));
                        }
                    }
                    refresh_connected_state(session, state);
                    state.close_modal();
                    state.push_item(TranscriptItem::System(format!(
                        "Connected custom provider '{provider_id}' ({base_url})."
                    )));
                    if let Some(w) = warning {
                        state.push_item(TranscriptItem::System(w));
                    }
                    trigger_model_refresh(&provider_id, session, state, true, agent_tx).await;
                }
            }
        }
        other => {
            let mut chars = other.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                if !ch.is_control() && !ch.is_whitespace() && !is_invisible_format_char(ch) {
                    if let Some(ref mut inp) = state.connect_input {
                        inp.value.push(ch);
                        inp.error = None;
                    }
                }
            }
        }
    }
}

/// Handles keyboard input while any non-approval selector modal is open.
#[cfg(test)]
pub(crate) async fn handle_non_approval_selector_key(
    key_str: &str,
    keybindings: &Keybindings,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> Option<tokio::task::AbortHandle> {
    handle_non_approval_selector_key_with_mcp(
        key_str,
        keybindings,
        session,
        state,
        agent_tx,
        None,
    )
    .await
}

pub(crate) async fn handle_non_approval_selector_key_with_mcp(
    key_str: &str,
    keybindings: &Keybindings,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    mcp_manager: Option<&mut McpManager>,
) -> Option<tokio::task::AbortHandle> {
    if key_str != "escape" && keybindings.matches(key_str, TuiAction::Interrupt) {
        state.close_modal();
        return None;
    }

    if crate::jobs::is_open(state) {
        crate::jobs::handle_key(key_str, session, state);
        return None;
    }
    if state.selector.as_ref().map(|s| s.kind) == Some(SelectorKind::ConnectInput) {
        handle_connect_input_key(key_str, session, state, agent_tx).await;
        return None;
    }

    if let Some(sel) = state.selector.as_mut() {
        if sel.kind != SelectorKind::ConnectMethod && update_selector_filter(sel, key_str) {
            sync_theme_preview(state);
            return None;
        }
    }

    let mut spawned = None;
    let is_settings = state.selector.as_ref().map(|s| s.kind) == Some(SelectorKind::Settings);
    match key_str {
        "left" | "right" if is_settings => {
            if state.is_busy {
                if let Some(ref mut sl) = state.selector.as_mut().and_then(|s| s.settings_list.as_mut()) {
                    sl.set_status("Cannot change settings while a turn is running.", true);
                } else {
                    state.close_modal();
                    state.push_item(TranscriptItem::System(
                        "Cannot change settings while a turn is running.".to_string(),
                    ));
                }
                return None;
            }
            if let Some(id) = state.selector.as_ref().and_then(settings_selected_id) {
                cycle_active_setting_and_refresh(&id, key_str == "right", session, state).await;
            }
        }
        "enter" | " " | "space" if key_str == "enter" || is_settings => {
            if is_settings {
                if state.is_busy {
                    if let Some(ref mut sl) = state.selector.as_mut().and_then(|s| s.settings_list.as_mut()) {
                        sl.set_status("Cannot change settings while a turn is running.", true);
                    } else {
                        state.close_modal();
                        state.push_item(TranscriptItem::System(
                            "Cannot change settings while a turn is running.".to_string(),
                        ));
                    }
                    return None;
                }
                if let Some(id) = state.selector.as_ref().and_then(settings_selected_id) {
                    cycle_active_setting_and_refresh(&id, true, session, state).await;
                }
                return None;
            }
            let item = state
                .selector
                .as_ref()
                .and_then(|s| s.list.selected_item())
                .cloned()?;
            let kind = state.selector.as_ref().map(|s| s.kind);
            if state.is_busy {
                let busy_msg = match kind {
                    Some(SelectorKind::Model) => {
                        Some("Cannot switch models while a turn is running.")
                    }
                    Some(SelectorKind::Tree) => {
                        Some("Cannot switch branches while a turn is running.")
                    }
                    Some(SelectorKind::Resume) if item.id == "__action:new_session" => {
                        Some("Cannot start a new session while a turn is running.")
                    }
                    Some(SelectorKind::Resume) if item.id != "__action:current_session" => {
                        Some("Cannot switch sessions while a turn is running.")
                    }
                    Some(SelectorKind::Login) | Some(SelectorKind::ConnectMethod) => {
                        Some("Cannot modify provider credentials while a turn is running.")
                    }
                    _ => None,
                };
                if let Some(msg) = busy_msg {
                    state.status = Some(msg.to_string());
                    state.push_item(TranscriptItem::System(msg.to_string()));
                    return None;
                }
            }
            state.selector = None;
            state.bump_modal_generation();
            if kind != Some(SelectorKind::Theme) {
                if let Some(orig) = state.theme_preview_restore.take() {
                    state.set_theme(orig);
                }
            }
            match kind {
                Some(SelectorKind::Model) => {
                    if item.id == "__action:connect_provider" {
                        open_connect_provider_selector(session, state);
                    } else if item.id == "__action:refresh_models" {
                        trigger_model_refresh("__all__", session, state, true, agent_tx).await;
                    } else {
                        apply_interactive_model_switch(&item.id, session, state).await;
                    }
                }
                Some(SelectorKind::Mode) => {
                    match item.id.parse::<mehh_coding_agent::tool_inspection::PermissionMode>() {
                        Ok(mode) => {
                            if mode == mehh_coding_agent::tool_inspection::PermissionMode::Auto
                                && (!session.trusted || session.no_approve())
                            {
                                state.push_item(TranscriptItem::System(
                                    "Cannot enable 'auto' permission mode in an untrusted or --no-approve session."
                                        .to_string(),
                                ));
                            } else {
                                session.set_permission_mode(mode).await;
                                state.push_item(TranscriptItem::System(format!(
                                    "Permission mode set to: {} — {} (this session; use /settings to save default)",
                                    super::super::commands::permission_mode_label(mode),
                                    permission_mode_description(mode)
                                )));
                            }
                        }
                        Err(e) => state.push_item(TranscriptItem::System(e)),
                    }
                }
                Some(SelectorKind::Thinking) => {
                    let level = parse_thinking_level_str(&item.id).unwrap_or(ThinkingLevel::Off);
                    set_session_thinking_level(session, level);
                    state.push_item(TranscriptItem::System(format!(
                        "Thinking effort set to {} — {} (this session; use /settings to save default)",
                        thinking_level_label(level),
                        thinking_level_description(level)
                    )));
                }
                Some(SelectorKind::Theme) => {
                    let prev = state.theme_preview_restore.take();
                    let msg = apply_theme_choice(&item.id, session, state).await;
                    if !msg.starts_with("Theme set to") {
                        if let Some(orig) = prev {
                            state.set_theme(orig);
                        }
                    }
                    state.push_item(TranscriptItem::System(msg));
                }
                Some(SelectorKind::Tree) => {
                    match session.navigate_tree(&item.id, false, None).await {
                        Ok(_) => {
                            super::super::commands::finish_interactive_session_switch(
                                session, state,
                            )
                            .await;
                            crate::state::sync_state_from_session(state, session);
                            state.push_item(TranscriptItem::System(format!(
                                "Switched to branch at {}",
                                item.id
                            )));
                        }
                        Err(e) => state.push_item(TranscriptItem::System(format!(
                            "Failed to switch branch: {e}"
                        ))),
                    }
                }
                Some(SelectorKind::Resume) => {
                    if item.id == "__action:new_session" {
                        let _ = handle_slash_command(
                            "/new",
                            session,
                            state,
                            mcp_manager,
                        )
                        .await;
                    } else if item.id == "__action:current_session" {
                        // Already active; nothing to switch.
                    } else {
                        let active_dir = session
                            .session()
                            .file_path()
                            .and_then(std::path::Path::parent)
                            .map(std::path::Path::to_path_buf);
                        match SessionManager::open_session_checked_async(
                            std::path::Path::new(&item.id),
                            &session.cwd,
                            active_dir.as_deref(),
                            &session.path_policy(),
                        )
                        .await
                        {
                            Ok(mgr) => {
                                session.shell_jobs().shutdown().await;
                                session.session = mgr;
                                super::super::commands::finish_interactive_session_switch(
                                    session, state,
                                )
                                .await;
                                crate::state::sync_state_from_session(state, session);
                                state.push_item(TranscriptItem::System(format!(
                                    "Resumed session {}",
                                    session.session.session_id()
                                )));
                            }
                            Err(e) => state.push_item(TranscriptItem::System(format!(
                                "Failed to resume session: {e}"
                            ))),
                        }
                    }
                }
                Some(SelectorKind::Login) => {
                    open_connect_for_provider(&item.id, session, state);
                }
                Some(SelectorKind::ConnectMethod) => {
                    let target = state
                        .connect_provider_target
                        .take()
                        .unwrap_or_default();
                    if !target.is_empty() {
                        match item.id.as_str() {
                            "oauth" => {
                                let auth_file = state.auth_file.clone();
                                spawned = Some(spawn_oauth_login(
                                    &target,
                                    auth_file,
                                    state,
                                    agent_tx,
                                ));
                            }
                            "api_key" => {
                                if !state.has_tool_approval() {
                                    let display = mehh_ai::find_provider_spec(&target)
                                        .map(|s| s.display_name.to_string())
                                        .unwrap_or_else(|| target.clone());
                                    state.connect_input = Some(ConnectInputState {
                                        kind: ConnectInputKind::ApiKey {
                                            provider: target,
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
                            }
                            "refresh_models" => {
                                trigger_model_refresh(&target, session, state, true, agent_tx)
                                    .await;
                            }
                            "disconnect" => {
                                disconnect_provider(&target, session, state).await;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        "escape" => {
            let had_filter = state.selector.as_ref().is_some_and(|s| {
                !s.list.filter.is_empty()
                    || s.settings_list
                        .as_ref()
                        .is_some_and(|sl| !sl.filter.is_empty())
            });
            if had_filter {
                if let Some(sel) = state.selector.as_mut() {
                    sel.list.set_filter("");
                    if let Some(ref mut sl) = sel.settings_list {
                        sl.set_filter("");
                        sl.clear_status();
                    }
                }
                sync_theme_preview(state);
            } else {
                state.close_modal();
            }
        }
        "up" | "down" | "pageup" | "pagedown" => {
            if let Some(sel) = state.selector.as_mut() {
                if sel.kind == SelectorKind::Settings {
                    if let Some(ref mut sl) = sel.settings_list {
                        match key_str {
                            "up" => sl.move_up(),
                            "down" => sl.move_down(),
                            "pageup" => sl.page_up(),
                            "pagedown" => sl.page_down(),
                            _ => {}
                        }
                        sl.clear_status();
                        sync_settings_list_selection(sel);
                    } else {
                        match key_str {
                            "up" => sel.list.move_up(),
                            "down" => sel.list.move_down(),
                            "pageup" => sel.list.page_up(),
                            "pagedown" => sel.list.page_down(),
                            _ => {}
                        }
                    }
                } else {
                    match key_str {
                        "up" => sel.list.move_up(),
                        "down" => sel.list.move_down(),
                        "pageup" => sel.list.page_up(),
                        "pagedown" => sel.list.page_down(),
                        _ => {}
                    }
                }
            }
            sync_theme_preview(state);
        }
        _ => {}
    }
    spawned
}

/// Handles direct mouse wheel and click interactions across the TUI frame.
#[cfg(test)]
pub(crate) async fn handle_mouse_event(
    mouse: crossterm::event::MouseEvent,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    editor: &mut Editor,
    wheel_accelerator: &mut WheelScrollAccelerator,
    keybindings: &Keybindings,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> bool {
    handle_mouse_event_inner(
        mouse,
        session,
        state,
        editor,
        wheel_accelerator,
        keybindings,
        agent_tx,
    )
    .await
    .0
}

#[cfg(test)]
pub(crate) async fn handle_mouse_event_inner(
    mouse: crossterm::event::MouseEvent,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    editor: &mut Editor,
    wheel_accelerator: &mut WheelScrollAccelerator,
    keybindings: &Keybindings,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> (bool, Option<tokio::task::AbortHandle>) {
    handle_mouse_event_with_mcp(
        mouse,
        session,
        state,
        editor,
        wheel_accelerator,
        keybindings,
        agent_tx,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_mouse_event_with_mcp(
    mouse: crossterm::event::MouseEvent,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    editor: &mut Editor,
    wheel_accelerator: &mut WheelScrollAccelerator,
    keybindings: &Keybindings,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    mcp_manager: Option<&mut McpManager>,
) -> (bool, Option<tokio::task::AbortHandle>) {
    match mouse.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
            if state.inspector.tab.is_some() && state.selector.is_none() && !state.has_tool_approval() {
                state.inspector.handle_key(if up { "up" } else { "down" }, &state.items);
                return (true, None);
            }
            if state.selector.as_ref().is_some_and(|s| s.kind == SelectorKind::ToolApproval) {
                if state.prune_stale_tool_approval() {
                    return (true, None);
                }
                if !approval_guard_allows(
                    state.approval_first_rendered_at,
                    std::time::Instant::now(),
                ) {
                    return (false, None);
                }
            }
            if let Some(ref mut sel) = state.selector {
                if sel.kind == SelectorKind::ConnectInput {
                    return (false, None);
                }
                if sel.kind == SelectorKind::Settings {
                    if let Some(ref mut sl) = sel.settings_list {
                        if up {
                            sl.move_up();
                        } else {
                            sl.move_down();
                        }
                        sl.clear_status();
                        sync_settings_list_selection(sel);
                    } else if up {
                        sel.list.move_up();
                    } else {
                        sel.list.move_down();
                    }
                } else if up {
                    sel.list.move_up();
                } else {
                    sel.list.move_down();
                }
                sync_theme_preview(state);
                return (true, None);
            }
            if let Some(ref mut ac) = editor.autocomplete {
                if up {
                    ac.move_up();
                } else {
                    ac.move_down();
                }
                return (true, None);
            }
            static SCROLL_EPOCH: std::sync::OnceLock<std::time::Instant> =
                std::sync::OnceLock::new();
            let now_ms = SCROLL_EPOCH
                .get_or_init(std::time::Instant::now)
                .elapsed()
                .as_secs_f64()
                * 1000.0;
            let lines = wheel_accelerator.next(if up { -1 } else { 1 }, now_ms);
            let max_scroll = state.last_max_scroll.load(Ordering::Relaxed);
            if up {
                scroll_up_anchored(state, lines, max_scroll);
            } else {
                scroll_down_anchored(state, lines, max_scroll);
            }
            (true, None)
        }
        MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
            let row = mouse.row as usize;
            let col = mouse.column as usize;
            let action = state
                .click_regions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .rfind(|r| r.row == row && col >= r.col_start && col < r.col_end)
                .map(|r| r.action.clone());

            let Some(action) = action else {
                return (false, None);
            };

            if state.has_tool_approval() && !matches!(action, ClickAction::ApproveToolChoice(_)) {
                return (false, None);
            }
            if state.selector.is_some()
                && !matches!(
                    action,
                    ClickAction::SelectModalRow(_)
                        | ClickAction::ClickSettingsRow { .. }
                        | ClickAction::ApproveToolChoice(_)
                        | ClickAction::CloseModal
                )
            {
                return (false, None);
            }

            let mut spawned_task = None;
            match action {
                ClickAction::OpenModelPicker => {
                    if state.is_busy {
                        state.push_item(TranscriptItem::System(
                            "Cannot switch models while a turn is running.".to_string(),
                        ));
                    } else {
                        open_model_selector(session, state);
                    }
                }
                ClickAction::OpenConnectProvider => {
                    if state.is_busy {
                        state.push_item(TranscriptItem::System(
                            "Cannot connect a provider while a turn is running.".to_string(),
                        ));
                    } else {
                        open_connect_provider_selector(session, state);
                    }
                }
                ClickAction::CycleThinking => {
                    cycle_session_thinking(session, state);
                }
                ClickAction::OpenModePicker => {
                    let _ = handle_slash_command("/mode", session, state, None).await;
                }
                ClickAction::OpenSandboxStatus => {
                    state.push_item(TranscriptItem::System(
                        crate::commands::format_sandbox_status(session).await,
                    ));
                }
                ClickAction::OpenSessionSwitcher => {
                    open_session_switcher(session, state).await;
                }
                ClickAction::NewSession => {
                    if state.is_busy {
                        state.push_item(TranscriptItem::System(
                            "Cannot start a new session while a turn is running.".to_string(),
                        ));
                    } else {
                        let _ = handle_slash_command(
                            "/new",
                            session,
                            state,
                            mcp_manager,
                        )
                        .await;
                    }
                }
                ClickAction::OpenSettings => {
                    if state.is_busy {
                        state.push_item(TranscriptItem::System(
                            "Cannot change settings while a turn is running.".to_string(),
                        ));
                    } else {
                        let _ = handle_slash_command("/settings", session, state, None).await;
                    }
                }
                ClickAction::OpenHelp => {
                    let _ = handle_slash_command("/help", session, state, None).await;
                }
                ClickAction::Inspect(tab, item) => state.inspector.open(tab, item),
                ClickAction::AgentDetail(id) => state.inspector.open_agent(id),
                ClickAction::CloseInspector => state.inspector.handle_key("escape", &state.items),
                ClickAction::JobDetail(id) => {
                    let jobs = crate::jobs::active_job_rows(state, session);
                    if let Some(job) = jobs.into_iter().find(|row| row.key.id == id) {
                        state.inspector.close();
                        crate::jobs::open(state, session);
                        if crate::jobs::is_open(state) {
                            state.jobs.view = crate::jobs::View::Detail(job.key);
                            crate::jobs::refresh(state, session);
                        }
                    }
                }
                ClickAction::OpenJobs => {
                    state.inspector.close();
                    crate::jobs::open(state, session);
                }
                ClickAction::ScrollToBottom => {
                    state.scroll_offset = 0;
                    state.scroll_anchor.store(0, Ordering::Relaxed);
                }
                ClickAction::SelectModalRow(idx) => {
                    if state.rendered_modal_generation.load(Ordering::Relaxed)
                        != state.modal_generation
                    {
                        return (false, None);
                    }
                    let Some(ref mut sel) = state.selector else {
                        return (false, None);
                    };
                    if matches!(
                        sel.kind,
                        SelectorKind::Settings
                            | SelectorKind::ConnectInput
                            | SelectorKind::ToolApproval
                    ) {
                        return (false, None);
                    }
                    if idx >= sel.list.filtered_indices().len() {
                        return (false, None);
                    }
                    sel.list.selected = idx;
                    spawned_task = handle_non_approval_selector_key_with_mcp(
                        "enter",
                        keybindings,
                        session,
                        state,
                        agent_tx,
                        mcp_manager,
                    )
                    .await;
                }
                ClickAction::ClickSettingsRow {
                    filtered_idx,
                    setting_id,
                } => {
                    if state.rendered_modal_generation.load(Ordering::Relaxed)
                        != state.modal_generation
                    {
                        return (false, None);
                    }
                    if state.is_busy {
                        if let Some(ref mut sl) =
                            state.selector.as_mut().and_then(|s| s.settings_list.as_mut())
                        {
                            sl.set_status("Cannot change settings while a turn is running.", true);
                        } else {
                            state.close_modal();
                            state.push_item(TranscriptItem::System(
                                "Cannot change settings while a turn is running.".to_string(),
                            ));
                        }
                        return (true, None);
                    }
                    let Some(ref mut sel) = state.selector else {
                        return (false, None);
                    };
                    if sel.kind != SelectorKind::Settings {
                        return (false, None);
                    }
                    if let Some(ref mut sl) = sel.settings_list {
                        let sl_filtered = sl.filtered_indices();
                        let Some(&raw_idx) = sl_filtered.get(filtered_idx) else {
                            return (false, None);
                        };
                        if sl.items.get(raw_idx).is_none_or(|it| it.id != setting_id) {
                            return (false, None);
                        }
                        sl.selected = filtered_idx;
                        sync_settings_list_selection(sel);
                    } else {
                        let list_filtered = sel.list.filtered_indices();
                        let Some(&raw_idx) = list_filtered.get(filtered_idx) else {
                            return (false, None);
                        };
                        if sel.list.items.get(raw_idx).is_none_or(|it| it.id != setting_id) {
                            return (false, None);
                        }
                        sel.list.selected = filtered_idx;
                    }
                    cycle_active_setting_and_refresh(&setting_id, true, session, state).await;
                }
                ClickAction::ApproveToolChoice(choice_id) => {
                    if state.prune_stale_tool_approval() {
                        return (true, None);
                    }
                    if !approval_guard_allows(
                        state.approval_first_rendered_at,
                        std::time::Instant::now(),
                    ) {
                        return (false, None);
                    }
                    if state.denial_guidance.is_some() {
                        return (false, None);
                    }
                    if let Some(decision) =
                        tool_approval_decision("enter", keybindings, Some(&choice_id))
                    {
                        apply_tool_approval_decision(decision, session, state).await;
                    }
                }
                ClickAction::SelectAutocompleteRow(idx) => {
                    if state.rendered_autocomplete_generation.load(Ordering::Relaxed)
                        != state.autocomplete_generation
                    {
                        return (false, None);
                    }
                    let Some(ref mut ac) = editor.autocomplete else {
                        return (false, None);
                    };
                    if idx >= ac.filtered_indices().len() {
                        return (false, None);
                    }
                    ac.selected = idx;
                    if editor.accept_autocomplete() {
                        super::super::commands::update_autocomplete_for_state(
                            editor,
                            session,
                            state,
                            Some(agent_tx),
                        );
                    }
                }
                ClickAction::CloseModal => {
                    if state.rendered_modal_generation.load(Ordering::Relaxed)
                        != state.modal_generation
                    {
                        return (false, None);
                    }
                    if !state.has_tool_approval() && state.selector.is_some() {
                        state.close_modal();
                    }
                }
            }
            (true, spawned_task)
        }
        MouseEventKind::Down(crossterm::event::MouseButton::Right) => {
            if state.has_tool_approval() {
                return (false, None);
            }
            let row = mouse.row as usize;
            let col = mouse.column as usize;
            let action = state
                .click_regions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .rfind(|r| r.row == row && col >= r.col_start && col < r.col_end)
                .map(|r| r.action.clone());

            match action {
                Some(ClickAction::CycleThinking) if state.selector.is_none() => {
                    let _ = handle_slash_command("/thinking", session, state, None).await;
                    (true, None)
                }
                Some(ClickAction::SelectModalRow(idx)) => {
                    if state.rendered_modal_generation.load(Ordering::Relaxed)
                        != state.modal_generation
                    {
                        return (false, None);
                    }
                    if let Some(ref mut sel) = state.selector {
                        if matches!(
                            sel.kind,
                            SelectorKind::Settings
                                | SelectorKind::ConnectInput
                                | SelectorKind::ToolApproval
                        ) {
                            return (false, None);
                        }
                        if idx >= sel.list.filtered_indices().len() {
                            return (false, None);
                        }
                        sel.list.selected = idx;
                        sync_theme_preview(state);
                        return (true, None);
                    }
                    (false, None)
                }
                _ => (false, None),
            }
        }
        _ => (false, None),
    }
}

pub(crate) const APPROVAL_MIN_DISPLAY_MS: u64 = 250;

pub(crate) fn approval_guard_allows(
    first_rendered_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    first_rendered_at.is_some_and(|t| {
        now.saturating_duration_since(t) >= Duration::from_millis(APPROVAL_MIN_DISPLAY_MS)
    })
}

pub(crate) const MODAL_TEXT_MAX_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModalTextKey {
    Changed,
    Ignored,
}

/// Applies a single-line text editing keypress (`backspace`, `space`, or printable grapheme)
/// to `buf` with grapheme-aware deletion and a bounded byte cap.
pub(crate) fn apply_modal_text_key(
    buf: &mut String,
    key: &str,
    max_bytes: usize,
) -> ModalTextKey {
    if key == "backspace" {
        return if mehh_tui::pop_last_grapheme(buf) {
            ModalTextKey::Changed
        } else {
            ModalTextKey::Ignored
        };
    }
    let ch = if key == "space" {
        " "
    } else if mehh_tui::is_insertable_key_text(key) {
        key
    } else {
        return ModalTextKey::Ignored;
    };
    if buf.len().saturating_add(ch.len()) <= max_bytes {
        buf.push_str(ch);
        ModalTextKey::Changed
    } else {
        ModalTextKey::Ignored
    }
}

pub(crate) fn format_queue_label(raw_msg: &str, attached_count: usize) -> String {
    if raw_msg.is_empty() && attached_count > 0 {
        format!(
            "[{} image{} attached]",
            attached_count,
            if attached_count == 1 { "" } else { "s" }
        )
    } else if is_sensitive_prompt_entry(raw_msg) {
        "[redacted]".into()
    } else {
        let clean = mehh_tui::sanitize_terminal_text(raw_msg, false);
        mehh_tui::truncate_to_width(&clean.replace(['\n', '\r'], " "), 80, "…", false)
    }
}

/// Formats single-line modal input text for display, masking sensitive content.
pub(crate) fn format_modal_text_display(text: &str) -> String {
    if is_sensitive_prompt_entry(text) {
        "[sensitive input blocked]".to_string()
    } else {
        mehh_tui::sanitize_terminal_text(text, false)
    }
}

/// Renders a single-line modal input keeping the end of the text and cursor `▏` visible within `max_width`.
pub(crate) fn format_modal_input_tail(prefix: &str, text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    const CURSOR: &str = "▏";
    let display = format_modal_text_display(text);
    let prefix_w = mehh_tui::visible_width(prefix);
    let cursor_w = mehh_tui::visible_width(CURSOR);
    let display_w = mehh_tui::visible_width(&display);
    if prefix_w + display_w + cursor_w <= max_width {
        return format!("{prefix}{display}{CURSOR}");
    }
    let avail = max_width.saturating_sub(prefix_w + cursor_w + 1);
    if avail == 0 {
        let start = display_w.saturating_sub(max_width.saturating_sub(cursor_w));
        let tail = mehh_tui::slice_by_column(&display, start, display_w);
        return format!("{tail}{CURSOR}");
    }
    let start = display_w.saturating_sub(avail);
    let tail = mehh_tui::slice_by_column(&display, start, display_w);
    format!("{prefix}…{tail}{CURSOR}")
}

pub(crate) async fn handle_tool_approval_key(
    key_str: &str,
    keybindings: &Keybindings,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) -> bool {
    if state.prune_stale_tool_approval() {
        return false;
    }
    let Some(rendered_at) = state.approval_first_rendered_at else {
        // Zero-frame guard: prompt has not rendered yet, reject all approval keypresses.
        return false;
    };
    if !approval_guard_allows(Some(rendered_at), std::time::Instant::now()) {
        return false;
    }
    if let Some(text) = &mut state.denial_guidance {
        if key_str == "escape" {
            state.denial_guidance = None;
            return false;
        }
        if keybindings.matches(key_str, TuiAction::Interrupt) {
            state.denial_guidance = None;
        } else {
            match key_str {
                "enter" => {
                    let guidance = text.trim().to_owned();
                    if guidance.is_empty() {
                        state.push_item(TranscriptItem::System(
                            "Enter denial guidance first, or press Esc to go back.".to_string(),
                        ));
                        return false;
                    }
                    if is_sensitive_prompt_entry(&guidance) {
                        state.push_item(TranscriptItem::System(
                            "Sensitive input was not sent as denial guidance.".to_string(),
                        ));
                        return false;
                    }
                    if state
                        .pending_approval
                        .as_ref()
                        .is_some_and(|p| !p.reply_tx.is_closed())
                    {
                        let label = format_queue_label(&guidance, 0);
                        session.enqueue_input(false, guidance, Vec::new(), label, 0);
                        let deny = ToolApprovalDecision {
                            allow: false,
                            persist_rule: false,
                            session_rule: false,
                        };
                        apply_tool_approval_decision(deny, session, state).await;
                        return true;
                    }
                }
                other => {
                    let _ = apply_modal_text_key(text, other, MODAL_TEXT_MAX_BYTES);
                }
            }
            return false;
        }
    } else if keybindings.matches(key_str, TuiAction::Interrupt) {
        state.denial_guidance = None;
    } else if key_str == "g" {
        state.denial_guidance = Some(String::new());
        return false;
    }
    let selected_id = state
        .selector
        .as_ref()
        .and_then(|s| s.list.selected_item())
        .map(|i| i.id.clone());
    match key_str {
        "up" => {
            if let Some(sel) = state.selector.as_mut() {
                sel.list.move_up();
            }
            return false;
        }
        "down" => {
            if let Some(sel) = state.selector.as_mut() {
                sel.list.move_down();
            }
            return false;
        }
        "pageup" => {
            if let Some(sel) = state.selector.as_mut() {
                sel.list.page_up();
            }
            return false;
        }
        "pagedown" => {
            if let Some(sel) = state.selector.as_mut() {
                sel.list.page_down();
            }
            return false;
        }
        _ => {}
    }

    if let Some(decision) = tool_approval_decision(key_str, keybindings, selected_id.as_deref()) {
        apply_tool_approval_decision(decision, session, state).await;
        return true;
    }
    false
}

pub(crate) fn matches_slash_command(input: &str, cmd: &str) -> bool {
    let trimmed = input.trim();
    let Some(prefix) = trimmed.get(..cmd.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(cmd) {
        return false;
    }
    let rest = &trimmed[cmd.len()..];
    rest.is_empty() || rest.starts_with(char::is_whitespace)
}

pub(crate) fn is_login_slash_command(input: &str) -> bool {
    matches_slash_command(input, "/login")
}

pub(crate) fn is_undo_slash_command(input: &str) -> bool {
    matches_slash_command(input, "/undo")
}

const MAX_PERSISTED_HISTORY_ENTRIES: usize = 500;

/// Returns `true` when `entry` contains login/connect secrets, API keys, or bearer tokens
/// that must never remain in editor history or be written to `history.jsonl`.
pub(crate) fn is_sensitive_prompt_entry(entry: &str) -> bool {
    let candidate =
        crate::state::peel_follow_up_prefixes(entry.trim_start()).trim_start();
    let matches_cmd = |cmd: &str| {
        candidate
            .get(..cmd.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(cmd))
            && candidate[cmd.len()..].starts_with(char::is_whitespace)
    };
    if matches_cmd("/login") || matches_cmd("/connect") {
        return true;
    }
    let lower = candidate.to_ascii_lowercase();
    if lower.contains("--api-key") || lower.contains("bearer ") {
        return true;
    }
    candidate
        .split(|c: char| c.is_whitespace() || c == '=')
        .any(|tok| {
            let t = tok.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';'));
            t.starts_with("sk-")
                || t.starts_with("sk-ant-")
                || t.starts_with("AIza")
                || t.starts_with("ghp_")
        })
}

pub(crate) fn scrub_sensitive_submission(editor: &mut Editor) {
    editor.scrub_last_history_if(is_sensitive_prompt_entry);
}

pub(crate) fn prompt_history_path() -> Option<std::path::PathBuf> {
    mehh_coding_agent::settings::SettingsManager::global_path()
        .ok()
        .and_then(|p| p.parent().map(|dir| dir.join("history.jsonl")))
}

static PROMPT_HISTORY_IO_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> =
    std::sync::OnceLock::new();

fn read_prompt_history_unlocked(path: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(text) = serde_json::from_str::<String>(trimmed) {
            if !text.trim().is_empty() && !is_sensitive_prompt_entry(&text) {
                entries.push(text);
            }
        }
    }
    if entries.len() > MAX_PERSISTED_HISTORY_ENTRIES {
        entries.drain(..entries.len() - MAX_PERSISTED_HISTORY_ENTRIES);
    }
    entries
}

pub(crate) fn load_prompt_history_from(path: &Path) -> Vec<String> {
    let lock = PROMPT_HISTORY_IO_LOCK.get_or_init(|| std::sync::Mutex::new(()));
    let _guard = mehh_ai::lock_recover(lock);
    read_prompt_history_unlocked(path)
}

pub(crate) fn load_prompt_history() -> Vec<String> {
    let Some(path) = prompt_history_path() else {
        return Vec::new();
    };
    load_prompt_history_from(&path)
}

fn append_prompt_history_to(path: &Path, entry: &str) {
    let trimmed = entry.trim();
    if trimmed.is_empty() || is_sensitive_prompt_entry(trimmed) {
        return;
    }
    let lock = PROMPT_HISTORY_IO_LOCK.get_or_init(|| std::sync::Mutex::new(()));
    let _guard = mehh_ai::lock_recover(lock);
    let mut entries = read_prompt_history_unlocked(path);
    if entries.last().is_some_and(|prev| prev == trimmed) {
        return;
    }
    entries.push(trimmed.to_string());
    if entries.len() > MAX_PERSISTED_HISTORY_ENTRIES {
        entries.drain(..entries.len() - MAX_PERSISTED_HISTORY_ENTRIES);
    }
    let mut buf = String::new();
    for item in &entries {
        if let Ok(line) = serde_json::to_string(item) {
            buf.push_str(&line);
            buf.push('\n');
        }
    }
    let _ = mehh_coding_agent::settings::write_file_atomic(path, buf.as_bytes(), true);
}

#[cfg(test)]
pub(crate) fn append_prompt_history(entry: &str) {
    let trimmed = entry.trim();
    if trimmed.is_empty() || is_sensitive_prompt_entry(trimmed) {
        return;
    }
    let Some(path) = prompt_history_path() else {
        return;
    };
    append_prompt_history_to(&path, trimmed);
}

pub(crate) fn append_prompt_history_background(entry: String) {
    let trimmed = entry.trim();
    if trimmed.is_empty() || is_sensitive_prompt_entry(trimmed) {
        return;
    }
    // Resolve history path synchronously before spawning so test env guards never race.
    let Some(path) = prompt_history_path() else {
        return;
    };
    drop(tokio::task::spawn_blocking(move || {
        append_prompt_history_to(&path, &entry);
    }));
}

pub(crate) async fn queue_busy_submission(
    trimmed: &str,
    force_follow_up: bool,
    session: &AgentSession,
    state: &mut InteractiveState,
) -> bool {
    let trimmed = trimmed.trim();
    let inner = crate::state::peel_follow_up_prefixes(trimmed);
    if is_login_slash_command(trimmed) || is_login_slash_command(inner) {
        state.push_item(TranscriptItem::System(
            "Cannot run /login while a turn is running; wait for the turn to finish and retry."
                .to_string(),
        ));
        return false;
    }
    if is_undo_slash_command(trimmed) || is_undo_slash_command(inner) {
        state.push_item(TranscriptItem::System(
            "Cannot run /undo while a turn is running; wait for the turn to finish and retry."
                .to_string(),
        ));
        return false;
    }
    let blocked_cmd = super::super::commands::find_builtin_slash_command(trimmed)
        .filter(|cmd| !cmd.eq_ignore_ascii_case("/follow-up"))
        .or_else(|| {
            super::super::commands::find_builtin_slash_command(inner)
                .filter(|cmd| !cmd.eq_ignore_ascii_case("/follow-up"))
        });
    if let Some(cmd) = blocked_cmd {
        state.push_item(TranscriptItem::System(format!(
            "Cannot run {cmd} while a turn is running; wait for the turn to finish and retry."
        )));
        return false;
    }
    let has_follow_up_prefix = crate::state::strip_follow_up_prefix(trimmed).is_some()
        || trimmed.eq_ignore_ascii_case("/follow-up");
    if has_follow_up_prefix && inner.is_empty() {
        state.push_item(TranscriptItem::System(
            "Usage: /follow-up <message>".to_string(),
        ));
        return false;
    }
    let (is_follow_up, raw_msg) = if force_follow_up {
        let msg = if has_follow_up_prefix { inner } else { trimmed };
        if msg.is_empty() && state.pending_images.is_empty() {
            state.push_item(TranscriptItem::System(
                "Usage: /follow-up <message>".to_string(),
            ));
            return false;
        }
        (true, msg.to_string())
    } else {
        match route_busy_input(trimmed) {
            BusyInput::Steer(text) => (false, text),
            BusyInput::FollowUp(text) => (true, text),
        }
    };
    let (expanded_text, mut blocks) =
        match super::tasks::expand_session_input_with_files_async(session, &raw_msg, true).await {
            Ok(v) => v,
            Err(e) => {
                state.push_item(TranscriptItem::System(format!(
                    "Failed to attach @file: {e}"
                )));
                return false;
            }
        };
    let expanded_images = blocks
        .iter()
        .filter(|b| matches!(b, UserContentBlock::Image(_)))
        .count();
    let expanded_files = expanded_text
        .matches("<file name=\"")
        .count()
        .saturating_sub(raw_msg.matches("<file name=\"").count());
    let staged_images = state.pending_images.clone();
    if let Err(msg) = super::tasks::combine_blocks_with_images(&mut blocks, staged_images) {
        state.push_item(TranscriptItem::System(msg));
        return false;
    }
    let attached_count = std::mem::take(&mut state.pending_images).len();
    let label = format_queue_label(&raw_msg, attached_count);
    let attachments = attached_count + expanded_images + expanded_files;
    session.enqueue_input(is_follow_up, expanded_text, blocks, label.clone(), attachments);
    if is_follow_up {
        state.push_item(TranscriptItem::System(format!(
            "Queued follow-up: {label}"
        )));
    } else {
        state.push_item(TranscriptItem::System(format!(
            "Queued steering message: {label}"
        )));
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PasteDispatch {
    Noop,
    Redraw,
    RenderApprovalGuard,
}

pub(crate) fn prepare_editor_input(
    state: &mut InteractiveState,
    editor: &mut Editor,
    session: &AgentSession,
    tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
) -> (bool, bool) {
    let restored_draft = super::restore_pending_editor_text(state, editor);
    let mut warmed_ac = false;
    if std::mem::take(&mut state.file_completion_warmed)
        && state.selector.is_none()
        && !state.has_tool_approval()
    {
        update_autocomplete_for_state(editor, session, state, Some(tx));
        warmed_ac = true;
    }
    (restored_draft, warmed_ac)
}

pub(crate) fn process_paste_after_drain(
    pasted: &str,
    session: &AgentSession,
    state: &mut InteractiveState,
    editor: &mut Editor,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    prior_dirty: bool,
) -> PasteDispatch {
    let (restored_draft, warmed_ac) = prepare_editor_input(state, editor, session, agent_tx);
    if state.has_tool_approval() && state.approval_first_rendered_at.is_none() {
        return PasteDispatch::RenderApprovalGuard;
    }
    if handle_interactive_paste_with_tx(pasted, session, state, editor, Some(agent_tx))
        || prior_dirty
        || restored_draft
        || warmed_ac
    {
        PasteDispatch::Redraw
    } else {
        PasteDispatch::Noop
    }
}
