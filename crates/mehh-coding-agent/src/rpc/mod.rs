//! Headless RPC protocol for embedding the coding agent over asynchronous stdin/stdout or duplex streams.

mod protocol;
#[cfg(test)]
mod tests;

pub use protocol::format_rpc_event;
use protocol::{
    handle_concurrent_command, run_with_concurrent_commands, RpcOutput, MAX_PENDING_LINES,
    MAX_QUEUED_OUTBOUND_EVENTS, MAX_RPC_LINE_BYTES,
};

use anyhow::Result;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use mehh_agent::AgentEvent;
use mehh_ai::{Message, ThinkingLevel};

use crate::agent_session::AgentSession;
use crate::session::SessionManager;

struct SlotResetGuard(Arc<StdMutex<Option<CancellationToken>>>);

impl Drop for SlotResetGuard {
    fn drop(&mut self) {
        *mehh_ai::lock_recover(&self.0) = None;
    }
}

struct RpcDrainGuard {
    queue_state: Arc<(StdMutex<RpcEventQueue>, Notify)>,
    armed: bool,
}

impl Drop for RpcDrainGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut q = mehh_ai::lock_recover(&self.queue_state.0);
            q.closed = true;
            drop(q);
            self.queue_state.1.notify_one();
        }
    }
}

#[derive(Default)]
pub(crate) struct RpcEventQueue {
    pub(crate) events: VecDeque<AgentEvent>,
    pub(crate) closed: bool,
}

impl RpcEventQueue {
    pub(crate) fn push_bounded(&mut self, ev: AgentEvent) {
        if self.events.len() >= MAX_QUEUED_OUTBOUND_EVENTS {
            if let Some(idx) = self
                .events
                .iter()
                .position(|e| matches!(e, AgentEvent::MessageUpdate { .. }))
            {
                self.events.remove(idx);
                self.events.push_back(ev);
            } else if !matches!(ev, AgentEvent::MessageUpdate { .. }) {
                self.events.push_back(ev);
            }
        } else {
            self.events.push_back(ev);
        }
    }
}

async fn read_bounded_rpc_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> Result<usize> {
    out.clear();
    let mut raw = Vec::new();
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if raw.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                anyhow::bail!("RPC input line exceeded maximum size of {max_bytes} bytes");
            }
            raw.extend_from_slice(&avail[..take]);
            reader.consume(take);
            break;
        }
        let len = avail.len();
        if raw.len().saturating_add(len) > max_bytes {
            anyhow::bail!("RPC input line exceeded maximum size of {max_bytes} bytes");
        }
        raw.extend_from_slice(avail);
        reader.consume(len);
    }
    if raw.is_empty() {
        return Ok(0);
    }
    *out = String::from_utf8(raw)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(out.len())
}

/// Runs the agent session in RPC mode, reading JSONL commands from `reader` and writing
/// streamed events and command responses to `writer`.
pub(crate) fn final_assistant_stop_error(new_messages: &[Message]) -> Option<String> {
    new_messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::Assistant(a) => Some(a),
            _ => None,
        })
        .filter(|a| a.stop_reason.is_terminal_failure())
        .map(|a| {
            a.error_message
                .clone()
                .unwrap_or_else(|| format!("Agent stopped with {:?}", a.stop_reason))
        })
}

pub async fn run_rpc_mode<R, W>(session: &mut AgentSession, mut reader: R, writer: W) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let output = RpcOutput::new(writer);
    let mut pending_lines: VecDeque<String> = VecDeque::new();

    let (line_tx, mut line_rx) = tokio::sync::mpsc::channel::<Result<String>>(MAX_PENDING_LINES);
    let reader_fut = async move {
        let mut buf = String::new();
        loop {
            buf.clear();
            match read_bounded_rpc_line(&mut reader, &mut buf, MAX_RPC_LINE_BYTES).await {
                Ok(0) => break,
                Ok(_) => {
                    if line_tx.send(Ok(std::mem::take(&mut buf))).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = line_tx.send(Err(e)).await;
                    break;
                }
            }
        }
    };
    tokio::pin!(reader_fut);
    let mut reader_done = false;
    let mut rx_closed = false;

    loop {
        let raw_line = if let Some(queued) = pending_lines.pop_front() {
            queued
        } else {
            let mut next = None;
            while next.is_none() && !rx_closed {
                tokio::select! {
                    _ = reader_fut.as_mut(), if !reader_done => {
                        reader_done = true;
                    }
                    msg = line_rx.recv() => {
                        match msg {
                            Some(Ok(l)) => next = Some(l),
                            Some(Err(e)) => return Err(e),
                            None => {
                                rx_closed = true;
                            }
                        }
                    }
                }
            }
            match next {
                Some(l) => l,
                None => break,
            }
        };

        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let val: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                output
                    .send_error(None, "parse", &format!("Malformed JSON: {e}"))
                    .await?;
                continue;
            }
        };

        let id = val.get("id").and_then(|v| v.as_str());
        let cmd_type = match val.get("type").and_then(|v| v.as_str()) {
            Some(t) => t,
            None => {
                output
                    .send_error(id, "unknown", "Missing 'type' field in command")
                    .await?;
                continue;
            }
        };

        let sub_control = session.subagent_control();
        let steering_queue = session.steering_queue();
        let follow_queue = session.follow_up_queue();
        let cancel_slot = session.active_cancel_slot();
        let bash_cancel_slot = session.active_bash_cancel.clone();
        if handle_concurrent_command(
            &val,
            &output,
            &sub_control,
            &steering_queue,
            &follow_queue,
            &cancel_slot,
            &bash_cancel_slot,
        )
        .await?
        {
            continue;
        }

        match cmd_type {
            "prompt" => {
                let message = val.get("message").and_then(|v| v.as_str()).unwrap_or("");
                if message.trim().is_empty() {
                    output
                        .send_error(id, "prompt", "Message must not be empty")
                        .await?;
                    continue;
                }
                let queue_state = Arc::new((StdMutex::new(RpcEventQueue::default()), Notify::new()));
                let out_clone = output.clone();
                let queue_drain = Arc::clone(&queue_state);

                let drain_handle = tokio::spawn(async move {
                    loop {
                        let notified = queue_drain.1.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        let state = {
                            let mut q = mehh_ai::lock_recover(&queue_drain.0);
                            if let Some(ev) = q.events.pop_front() {
                                Some(Some(ev))
                            } else if q.closed {
                                Some(None)
                            } else {
                                None
                            }
                        };
                        match state {
                            Some(Some(ev)) => {
                                if out_clone.send_event(&ev).await.is_err() {
                                    break;
                                }
                            }
                            Some(None) => break,
                            None => notified.await,
                        }
                    }
                });
                let mut drain_guard = RpcDrainGuard {
                    queue_state: Arc::clone(&queue_state),
                    armed: true,
                };

                let queue_push = Arc::clone(&queue_state);
                let on_event: Arc<dyn Fn(AgentEvent) + Send + Sync> = Arc::new(move |ev| {
                    {
                        let mut q = mehh_ai::lock_recover(&queue_push.0);
                        q.push_bounded(ev);
                    }
                    queue_push.1.notify_one();
                });

                let cancel_slot = session.active_cancel_slot();
                *mehh_ai::lock_recover(&cancel_slot) = Some(CancellationToken::new());
                let _prompt_cancel_guard = SlotResetGuard(cancel_slot.clone());
                let sub_control = session.subagent_control();
                let steering_queue = session.steering_queue();
                let follow_queue = session.follow_up_queue();
                let bash_cancel_slot = session.active_bash_cancel.clone();
                let (prompt_res, prompt_aborted) = run_with_concurrent_commands(
                    session.prompt(message, Some(on_event)),
                    &mut reader_fut,
                    &mut reader_done,
                    &mut line_rx,
                    &mut rx_closed,
                    &mut pending_lines,
                    &output,
                    &sub_control,
                    &steering_queue,
                    &follow_queue,
                    &cancel_slot,
                    &bash_cancel_slot,
                )
                .await?;

                // Signal EOF before awaiting drain task so it exits cleanly after flushing buffered events.
                drain_guard.armed = false;
                {
                    let mut q = mehh_ai::lock_recover(&queue_state.0);
                    q.closed = true;
                }
                queue_state.1.notify_one();
                let _ = drain_handle.await;

                for warning in session.take_warnings() {
                    output
                        .send_raw(&serde_json::json!({
                            "type": "warning",
                            "message": warning,
                        }))
                        .await?;
                }

                match prompt_res {
                    Ok(new_messages) => {
                        let stop_err = final_assistant_stop_error(&new_messages);
                        if let Some(err_msg) = stop_err {
                            output.send_error(id, "prompt", &err_msg).await?;
                        } else if prompt_aborted {
                            output.send_error(id, "prompt", "Operation aborted").await?;
                        } else {
                            output.send_success(id, "prompt", None).await?;
                        }
                    }
                    Err(e) => {
                        output.send_error(id, "prompt", &e.to_string()).await?;
                    }
                }
            }
            "get_state" => {
                let state_data = serde_json::json!({
                    "model": session.model(),
                    "thinkingLevel": session.effective_thinking_level(),
                    "sessionId": session.session().session_id(),
                    "sessionFile": session.session().file_path().map(|p| p.to_string_lossy().to_string()),
                    "messageCount": session.session().entries().len(),
                });
                output
                    .send_success(id, "get_state", Some(state_data))
                    .await?;
            }
            "set_model" => {
                let provider = val.get("provider").and_then(|v| v.as_str()).unwrap_or("");
                let model_id = val
                    .get("modelId")
                    .or_else(|| val.get("model_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                let reg = match crate::models_config::ModelRegistry::load_with_discovered_or_default(
                    session.models_file(),
                    None,
                ) {
                    Ok((r, _)) => r,
                    Err(e) => {
                        output
                            .send_error(
                                id,
                                "set_model",
                                &format!("Failed to load models registry: {e}"),
                            )
                            .await?;
                        continue;
                    }
                };

                let model_opt = if provider.trim().is_empty() || model_id.trim().is_empty() {
                    None
                } else {
                    reg.resolve_or_infer_known_family(provider, Some(model_id))
                };
                let model = match model_opt {
                    Some(m) => m,
                    None => {
                        output
                            .send_error(
                                id,
                                "set_model",
                                &format!("Unknown model '{provider}/{model_id}'"),
                            )
                            .await?;
                        continue;
                    }
                };

                let resolved_key = if model.provider != "faux" && model.api != "faux" {
                    match crate::auth::resolve_api_key_async(
                        &model.provider,
                        None,
                        session.auth_file(),
                    )
                    .await
                    {
                        Ok(key) => key
                            .or_else(|| reg.provider_api_key(&model.provider).map(str::to_string)),
                        Err(e) => {
                            output
                                .send_error(
                                    id,
                                    "set_model",
                                    &format!("Failed to resolve provider credentials: {e}"),
                                )
                                .await?;
                            continue;
                        }
                    }
                } else {
                    None
                };

                let prev_provider = session.model.provider.clone();
                let prev_model_id = session.model.id.clone();
                let provider_changed =
                    !session.model.provider.eq_ignore_ascii_case(&model.provider);
                let prov = AgentSession::default_provider_for_model(&model);
                session.set_model(model.clone(), prov);
                if let Some(key) = resolved_key {
                    if provider_changed || !session.has_explicit_api_key() {
                        session.set_api_key(Some(key));
                    }
                }
                session.sync_thinking_for_model(true);
                session.record_model_change(&prev_provider, &prev_model_id);
                output
                    .send_success(id, "set_model", Some(serde_json::to_value(&model)?))
                    .await?;
            }
            "set_thinking_level" => {
                let prev_level = session.effective_thinking_level();
                let level_raw = val.get("level").filter(|v| !v.is_null());
                if let Some(lvl_json) = level_raw {
                    match serde_json::from_value::<ThinkingLevel>(lvl_json.clone()) {
                        Ok(lvl) => {
                            session.set_thinking_level(Some(lvl));
                            session.record_thinking_level_change(prev_level);
                            output.send_success(id, "set_thinking_level", None).await?;
                        }
                        Err(_) => {
                            output
                                .send_error(id, "set_thinking_level", "Invalid thinking level")
                                .await?;
                        }
                    }
                } else {
                    session.set_thinking_level(None);
                    session.record_thinking_level_change(prev_level);
                    output.send_success(id, "set_thinking_level", None).await?;
                }
            }
            "get_available_models" => match crate::models_config::ModelRegistry::load_with_discovered_or_default(
                session.models_file(),
                None,
            ) {
                Ok((reg, _)) => {
                    output
                        .send_success(
                            id,
                            "get_available_models",
                            Some(serde_json::json!({ "models": reg.models() })),
                        )
                        .await?;
                }
                Err(e) => {
                    output
                        .send_error(
                            id,
                            "get_available_models",
                            &format!("Failed to load models registry: {e}"),
                        )
                        .await?;
                }
            },
            "get_messages" => {
                let messages = session.session().build_context_messages();
                output
                    .send_success(
                        id,
                        "get_messages",
                        Some(serde_json::json!({ "messages": messages })),
                    )
                    .await?;
            }
            "get_entries" => {
                let entries = session.session().entries();
                let leaf_id = session.session().leaf_id();
                output
                    .send_success(
                        id,
                        "get_entries",
                        Some(serde_json::json!({ "entries": entries, "leafId": leaf_id })),
                    )
                    .await?;
            }
            "get_commands" => {
                let mut commands = Vec::new();
                for t in session.prompt_templates() {
                    commands.push(serde_json::json!({
                        "name": t.name,
                        "description": t.description,
                        "source": "prompt",
                    }));
                }
                for s in session.skills() {
                    commands.push(serde_json::json!({
                        "name": format!("skill:{}", s.name),
                        "description": s.description,
                        "source": "skill",
                    }));
                }
                output
                    .send_success(
                        id,
                        "get_commands",
                        Some(serde_json::json!({ "commands": commands })),
                    )
                    .await?;
            }
            "compact" => {
                let custom_inst = val
                    .get("customInstructions")
                    .or_else(|| val.get("custom_instructions"))
                    .and_then(|v| v.as_str());

                let cancel_slot = session.active_cancel_slot();
                *mehh_ai::lock_recover(&cancel_slot) = Some(CancellationToken::new());
                let _prompt_cancel_guard = SlotResetGuard(cancel_slot.clone());
                let sub_control = session.subagent_control();
                let steering_queue = session.steering_queue();
                let follow_queue = session.follow_up_queue();
                let bash_cancel_slot = session.active_bash_cancel.clone();
                let (compact_res, compact_aborted) = run_with_concurrent_commands(
                    session.compact(custom_inst),
                    &mut reader_fut,
                    &mut reader_done,
                    &mut line_rx,
                    &mut rx_closed,
                    &mut pending_lines,
                    &output,
                    &sub_control,
                    &steering_queue,
                    &follow_queue,
                    &cancel_slot,
                    &bash_cancel_slot,
                )
                .await?;

                for warning in session.take_warnings() {
                    output
                        .send_raw(&serde_json::json!({
                            "type": "warning",
                            "message": warning,
                        }))
                        .await?;
                }

                match compact_res {
                    Ok(summary) => {
                        if compact_aborted {
                            output.send_error(id, "compact", "Operation aborted").await?;
                        } else {
                            output
                                .send_success(
                                    id,
                                    "compact",
                                    Some(serde_json::json!({ "summary": summary })),
                                )
                                .await?;
                        }
                    }
                    Err(e) => {
                        output.send_error(id, "compact", &e.to_string()).await?;
                    }
                }
            }
            "new_session" => match session.session_mut().new_session() {
                Ok(_) => {
                    session.finish_session_switch().await;
                    output.send_success(id, "new_session", None).await?;
                }
                Err(e) => {
                    output.send_error(id, "new_session", &e.to_string()).await?;
                }
            },
            "cycle_model" => {
                let prev_model = session.model.clone();
                let prev_provider = session.provider.clone();
                let prev_api_key = session.api_key.clone();
                let prev_has_explicit_api_key = session.has_explicit_api_key();
                let prev_thinking_level = session.thinking_level;
                let prev_thinking_explicitly_off = session.thinking_explicitly_off;
                let prev_worker_api_key =
                    mehh_ai::lock_recover(&session.lead_worker).worker_api_key.clone();

                match session.cycle_model() {
                    Ok(Some(m)) => {
                        if let Err(e) = session.ensure_api_key(None).await {
                            session.set_model(prev_model, prev_provider);
                            if prev_has_explicit_api_key {
                                session.set_explicit_api_key(prev_api_key);
                            } else {
                                session.set_api_key(prev_api_key);
                            }
                            mehh_ai::lock_recover(&session.lead_worker)
                                .set_worker_api_key(prev_worker_api_key);
                            session.thinking_level = prev_thinking_level;
                            session.thinking_explicitly_off = prev_thinking_explicitly_off;
                            output
                                .send_error(
                                    id,
                                    "cycle_model",
                                    &format!("Failed to resolve provider credentials: {e}"),
                                )
                                .await?;
                        } else {
                            session.record_model_change(&prev_model.provider, &prev_model.id);
                            output
                                .send_success(id, "cycle_model", Some(serde_json::to_value(&m)?))
                                .await?;
                        }
                    }
                    Ok(None) => {
                        output.send_success(id, "cycle_model", None).await?;
                    }
                    Err(e) => {
                        output.send_error(id, "cycle_model", &e.to_string()).await?;
                    }
                }
            }
            "bash" => {
                let Some(bash_tool) = session.tools().iter().find(|t| t.name() == "bash").cloned()
                else {
                    output
                        .send_error(id, "bash", "bash tool is disabled for this session")
                        .await?;
                    continue;
                };
                let Some(command) = val
                    .get("command")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                else {
                    output
                        .send_error(id, "bash", "Missing or empty 'command' argument")
                        .await?;
                    continue;
                };
                let cancel = CancellationToken::new();
                let bash_cancel = cancel.clone();
                *mehh_ai::lock_recover(&session.active_bash_cancel) = Some(cancel.clone());
                let _bash_cancel_guard = SlotResetGuard(session.active_bash_cancel.clone());

                let mut args = serde_json::Map::new();
                args.insert("command".to_string(), serde_json::json!(command));
                if let Some(timeout) = val.get("timeout").filter(|v| !v.is_null()) {
                    args.insert("timeout".to_string(), timeout.clone());
                }
                if let Some(timeout_ms) = val.get("timeoutMs").filter(|v| !v.is_null()) {
                    args.insert("timeoutMs".to_string(), timeout_ms.clone());
                }

                // The RPC route must go through the same governance chain as
                // agent tool calls: security denies, persisted rules and
                // approval requirements all apply here too.
                let inspect_ctx = crate::tool_inspection::ToolInspectionContext {
                    tool_call_id: "rpc_bash".to_string(),
                    tool_name: "bash".to_string(),
                    args: args.clone(),
                    is_read_only: Some(false),
                    cwd: session.cwd.clone(),
                    origin: None,
                };
                let decision = session
                    .inspection_manager
                    .inspect_and_authorize(&inspect_ctx, session.approval_handler.as_deref())
                    .await;
                let args_for_audit = inspect_ctx.args;
                if decision.block {
                    drop(_bash_cancel_guard);
                    crate::audit::record_blocked_tool_call(
                        Some(&session.audit_log),
                        Some(&session.sandbox_config),
                        "rpc_bash",
                        "bash",
                        &args_for_audit,
                        "",
                    );
                    let reason = decision
                        .reason
                        .unwrap_or_else(|| "Tool blocked by security policy".to_string());
                    output.send_error(id, "bash", &reason).await?;
                } else {
                    // Keep reading commands while bash runs, otherwise
                    // `abort_bash` waits in the buffer until the command ends.
                    let cancel_slot = session.active_cancel_slot();
                    let sub_control = session.subagent_control();
                    let steering_queue = session.steering_queue();
                    let follow_queue = session.follow_up_queue();
                    let bash_cancel_slot = session.active_bash_cancel.clone();
                    let bash_start = std::time::Instant::now();
                    let (res, _) = run_with_concurrent_commands(
                        bash_tool.execute("rpc_bash", args, cancel, None),
                        &mut reader_fut,
                        &mut reader_done,
                        &mut line_rx,
                        &mut rx_closed,
                        &mut pending_lines,
                        &output,
                        &sub_control,
                        &steering_queue,
                        &follow_queue,
                        &cancel_slot,
                        &bash_cancel_slot,
                    )
                    .await?;
                    let bash_duration_ms = Some(bash_start.elapsed().as_millis() as u64);
                    drop(_bash_cancel_guard);
                    let res = crate::audit::redact_and_audit_tool_outcome(
                        "rpc_bash",
                        "bash",
                        &args_for_audit,
                        res,
                        Some(&session.sandbox_config),
                        Some(&session.audit_log),
                        "",
                        bash_duration_ms,
                    );

                    match res {
                        Ok(tool_res) => {
                            let text = tool_res
                                .content
                                .iter()
                                .filter_map(|b| match b {
                                    mehh_ai::ToolResultContentBlock::Text(t) => {
                                        Some(t.text.as_str())
                                    }
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            output
                                .send_success(
                                    id,
                                    "bash",
                                    Some(serde_json::json!({
                                        "output": text,
                                        "isError": tool_res.is_error.unwrap_or(false),
                                    })),
                                )
                                .await?;
                        }
                        Err(e) => {
                            if bash_cancel.is_cancelled()
                                || e.contains("Missing required parameter")
                            {
                                output.send_error(id, "bash", &e).await?;
                            } else {
                                output
                                    .send_success(
                                        id,
                                        "bash",
                                        Some(serde_json::json!({
                                            "output": e,
                                            "isError": true,
                                        })),
                                    )
                                    .await?;
                            }
                        }
                    }
                }
            }
            "fork" => {
                let entry_id = val
                    .get("entryId")
                    .or_else(|| val.get("entry_id"))
                    .and_then(|v| v.as_str());
                match session.session().fork_at(entry_id) {
                    Ok(forked) => {
                        let new_id = forked.session_id().to_string();
                        session.session = forked;
                        session.finish_session_switch().await;
                        output
                            .send_success(
                                id,
                                "fork",
                                Some(serde_json::json!({ "sessionId": new_id })),
                            )
                            .await?;
                    }
                    Err(e) => {
                        output.send_error(id, "fork", &e.to_string()).await?;
                    }
                }
            }
            "clone" => match session.session().clone_at_leaf() {
                Ok(cloned) => {
                    let new_id = cloned.session_id().to_string();
                    session.session = cloned;
                    session.finish_session_switch().await;
                    output
                        .send_success(
                            id,
                            "clone",
                            Some(serde_json::json!({ "sessionId": new_id })),
                        )
                        .await?;
                }
                Err(e) => {
                    output.send_error(id, "clone", &e.to_string()).await?;
                }
            },
            "switch_session" => {
                let session_path = val
                    .get("sessionPath")
                    .or_else(|| val.get("session_path"))
                    .or_else(|| val.get("path"))
                    .and_then(|v| v.as_str());
                match session_path {
                    Some(p) => {
                        let path = PathBuf::from(p);
                        let active_dir = session
                            .session()
                            .file_path()
                            .and_then(Path::parent)
                            .map(Path::to_path_buf);
                        match SessionManager::open_session_checked(
                            &path,
                            &session.cwd,
                            active_dir.as_deref(),
                            &session.path_policy(),
                            session.trusted,
                        ) {
                            Ok(opened) => {
                                let sid = opened.session_id().to_string();
                                session.session = opened;
                                session.finish_session_switch().await;
                                output
                                    .send_success(
                                        id,
                                        "switch_session",
                                        Some(serde_json::json!({ "sessionId": sid })),
                                    )
                                    .await?;
                            }
                            Err(e) => {
                                output
                                    .send_error(id, "switch_session", &e.to_string())
                                    .await?;
                            }
                        }
                    }
                    None => {
                        output
                            .send_error(id, "switch_session", "Missing 'sessionPath' argument")
                            .await?;
                    }
                }
            }
            "get_tree" => {
                let tree = session.session().build_rpc_tree();
                let leaf_id = session.session().leaf_id();
                output
                    .send_success(
                        id,
                        "get_tree",
                        Some(serde_json::json!({
                            "tree": tree,
                            "leafId": leaf_id,
                        })),
                    )
                    .await?;
            }
            "set_session_name" => {
                let name = val
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match name {
                    Some(n) => match session.session_mut().set_session_name(Some(n)) {
                        Ok(()) => {
                            output.send_success(id, "set_session_name", None).await?;
                        }
                        Err(e) => {
                            output
                                .send_error(id, "set_session_name", &e.to_string())
                                .await?;
                        }
                    },
                    None => {
                        output
                            .send_error(id, "set_session_name", "Session name cannot be empty")
                            .await?;
                    }
                }
            }
            _ => {
                output
                    .send_error(id, cmd_type, &format!("Unsupported command: {cmd_type}"))
                    .await?;
            }
        }
    }

    Ok(())
}
