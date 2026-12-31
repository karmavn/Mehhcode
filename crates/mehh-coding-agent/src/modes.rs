//! Non-interactive and interactive execution modes for CLI and script execution.

use anyhow::Result;
use std::io::Write;
use std::sync::{Arc, Mutex};

use mehh_agent::AgentEvent;
use mehh_ai::{AssistantMessageEvent, Message};
#[cfg(test)]
use mehh_ai::StopReason;

use crate::agent_session::AgentSession;

/// Output rendering mode for print executions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    Text,
    Json,
}

/// Executes a single prompt in print mode, streaming events according to `mode`.
/// Returns the text content of the final assistant message.
pub async fn run_print_mode(
    session: &mut AgentSession,
    prompt: &str,
    mode: OutputMode,
) -> Result<String> {
    run_print_mode_content(
        session,
        mehh_ai::UserContent::Text(prompt.to_string()),
        mode,
    )
    .await
}

/// Streams `OutputMode::Text` deltas to an arbitrary `Write` sink, inserting a
/// newline separator between consecutive assistant messages so multi-step replies
/// do not concatenate mid-word.
struct TextModeStreamPrinter<W: Write> {
    writer: W,
    streamed_any: bool,
    need_separator: bool,
    last_ended_with_newline: bool,
    buffer_until_finish: bool,
    pending_notices: Vec<String>,
}

impl<W: Write> TextModeStreamPrinter<W> {
    #[cfg(test)]
    fn new(writer: W) -> Self {
        Self::with_buffering(writer, false)
    }

    fn with_buffering(writer: W, buffer_until_finish: bool) -> Self {
        Self {
            writer,
            streamed_any: false,
            need_separator: false,
            last_ended_with_newline: false,
            buffer_until_finish,
            pending_notices: Vec::new(),
        }
    }

    fn handle_event(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::MessageUpdate {
                assistant_message_event: AssistantMessageEvent::TextDelta { delta, .. },
                ..
            } => {
                if self.buffer_until_finish || delta.is_empty() {
                    return;
                }
                if self.need_separator {
                    if !self.last_ended_with_newline {
                        let _ = writeln!(self.writer);
                    }
                    self.need_separator = false;
                }
                let _ = write!(self.writer, "{delta}");
                let _ = self.writer.flush();
                self.streamed_any = true;
                self.last_ended_with_newline = delta.ends_with('\n');
            }
            AgentEvent::MessageEnd {
                message: Message::Assistant(_),
            } if !self.buffer_until_finish && self.streamed_any => {
                self.need_separator = true;
            }
            AgentEvent::MessageEnd {
                message: Message::ToolResult(tr),
            } if tr.is_error => {
                // Surface anti-loop termination explanations in text mode from typed
                // harness metadata only — never scan raw tool output text.
                let break_notice = tr
                    .details
                    .as_ref()
                    .and_then(|d| d.get("harnessSemanticBreakNotice"))
                    .and_then(|v| v.as_str());
                if let Some(notice) = break_notice {
                    if self.buffer_until_finish {
                        self.pending_notices.push(notice.to_string());
                        return;
                    }
                    if self.need_separator && !self.last_ended_with_newline {
                        let _ = writeln!(self.writer);
                    }
                    let _ = writeln!(self.writer, "{notice}");
                    let _ = self.writer.flush();
                    self.streamed_any = true;
                    self.need_separator = false;
                    self.last_ended_with_newline = true;
                }
            }
            _ => {}
        }
    }
    fn finish(&mut self, final_text: &str) {
        if self.buffer_until_finish {
            let mut wrote = false;
            for notice in self.pending_notices.drain(..) {
                let _ = writeln!(self.writer, "{notice}");
                wrote = true;
            }
            if !final_text.is_empty() {
                if final_text.ends_with('\n') {
                    let _ = write!(self.writer, "{final_text}");
                } else {
                    let _ = writeln!(self.writer, "{final_text}");
                }
                wrote = true;
            }
            if wrote {
                let _ = self.writer.flush();
            }
            return;
        }
        if self.streamed_any {
            if !self.last_ended_with_newline {
                let _ = writeln!(self.writer);
                let _ = self.writer.flush();
            }
        } else if !final_text.is_empty() {
            let _ = writeln!(self.writer, "{final_text}");
            let _ = self.writer.flush();
        }
    }
}

/// Executes arbitrary user content in print mode, streaming events according to `mode`.
/// Returns the text content of the final assistant message.
pub async fn run_print_mode_content(
    session: &mut AgentSession,
    content: mehh_ai::UserContent,
    mode: OutputMode,
) -> Result<String> {
    run_print_mode_content_inner(session, content, mode, true).await
}

/// Executes pre-expanded user content in print mode without re-running `/template`
/// or `/skill:` expansion over attached `<file>` blocks.
pub async fn run_print_mode_content_pre_expanded(
    session: &mut AgentSession,
    content: mehh_ai::UserContent,
    mode: OutputMode,
) -> Result<String> {
    run_print_mode_content_inner(session, content, mode, false).await
}

async fn run_print_mode_content_inner(
    session: &mut AgentSession,
    content: mehh_ai::UserContent,
    mode: OutputMode,
    expand_input: bool,
) -> Result<String> {
    let mut text_printer: Option<Arc<Mutex<TextModeStreamPrinter<std::io::Stdout>>>> = None;
    let on_event: Arc<dyn Fn(AgentEvent) + Send + Sync> = match mode {
        OutputMode::Json => {
            let json_buf = Mutex::new(Vec::<u8>::with_capacity(512));
            Arc::new(move |event: AgentEvent| {
                let mut buf = mehh_ai::lock_recover(&json_buf);
                buf.clear();
                if serde_json::to_writer(&mut *buf, &event).is_ok() {
                    buf.push(b'\n');
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(&buf);
                    let _ = out.flush();
                }
            })
        }
        OutputMode::Text => {
            let buffer_until_finish = session.has_active_review_route();
            let printer = Arc::new(Mutex::new(TextModeStreamPrinter::with_buffering(
                std::io::stdout(),
                buffer_until_finish,
            )));
            let printer_cb = printer.clone();
            text_printer = Some(printer);
            Arc::new(move |event: AgentEvent| {
                mehh_ai::lock_recover(&printer_cb).handle_event(&event);
            })
        }
    };

    let prompt_res = session
        .prompt_content_with_expand(content, Some(on_event), expand_input)
        .await;
    let warnings = session.take_warnings();
    let new_messages = match prompt_res {
        Ok(msgs) => msgs,
        Err(err) => {
            if let Some(ref printer) = text_printer {
                mehh_ai::lock_recover(printer).finish("");
            }
            for warning in warnings {
                eprintln!("{warning}");
            }
            return Err(err);
        }
    };

    let final_assistant = new_messages.iter().rev().find_map(|m| match m {
        Message::Assistant(a) => Some(a),
        _ => None,
    });

    if let Some(ast) = final_assistant {
        if ast.stop_reason.is_terminal_failure() {
            if let Some(ref printer) = text_printer {
                mehh_ai::lock_recover(printer).finish("");
            }
            for warning in warnings {
                eprintln!("{warning}");
            }
            anyhow::bail!(
                "{}",
                ast.error_message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Agent stopped with {:?}", ast.stop_reason))
            );
        }
    }

    let final_text = final_assistant
        .map(|a| a.text_content())
        .unwrap_or_default();

    if let Some(printer) = text_printer {
        mehh_ai::lock_recover(&printer).finish(&final_text);
    }
    for warning in warnings {
        eprintln!("{warning}");
    }

    Ok(final_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionManager;
    use crate::settings::Settings;
    use mehh_ai::{faux_model, now_ms, AssistantMessage, FauxProvider, TextContent, Usage};

    #[tokio::test]
    async fn test_run_print_mode_propagates_provider_error() {
        let dir = std::env::temp_dir().join(format!("mehh_print_err_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let faux = Arc::new(FauxProvider::with_responses(vec![AssistantMessage {
            content: vec![mehh_ai::AssistantContentBlock::Text(TextContent {
                text: String::new(),
                text_signature: None,
            })],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux-model".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            error_message: Some("upstream 500 failure".to_string()),
            timestamp: now_ms(),
        }]));
        let mut session = AgentSession::new(
            dir.clone(),
            faux_model(),
            faux,
            SessionManager::in_memory(&dir),
            Settings::default(),
        );
        let err = run_print_mode(&mut session, "hello", OutputMode::Json)
            .await
            .expect_err("print mode must fail when assistant stops with Error");
        assert!(format!("{err:#}").contains("upstream 500 failure"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn print_mode_text_separates_consecutive_assistant_messages_with_newline() {
        let dir = std::env::temp_dir().join(format!("mehh_print_sep_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let ast = |stop_reason| AssistantMessage {
            content: vec![],
            api: "faux".to_string(),
            provider: "faux".to_string(),
            model: "faux".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason,
            error_message: None,
            timestamp: now_ms(),
        };
        let mut buf = Vec::<u8>::new();
        {
            let mut printer = TextModeStreamPrinter::new(&mut buf);
            printer.handle_event(&AgentEvent::MessageUpdate {
                message: ast(StopReason::Stop),
                assistant_message_event: AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: "Step one.".to_string(),
                    partial: ast(StopReason::Stop),
                },
            });
            printer.handle_event(&AgentEvent::MessageEnd {
                message: Message::Assistant(ast(StopReason::ToolUse)),
            });
            printer.handle_event(&AgentEvent::MessageUpdate {
                message: ast(StopReason::Stop),
                assistant_message_event: AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: "Step two.".to_string(),
                    partial: ast(StopReason::Stop),
                },
            });
        }
        let rendered = String::from_utf8(buf).unwrap();
        assert_eq!(rendered, "Step one.\nStep two.");

        let mut out_with_nl = Vec::<u8>::new();
        {
            let mut printer = TextModeStreamPrinter::new(&mut out_with_nl);
            printer.handle_event(&AgentEvent::MessageUpdate {
                message: ast(StopReason::Stop),
                assistant_message_event: AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: "Already terminated\n".to_string(),
                    partial: ast(StopReason::Stop),
                },
            });
            printer.finish("Already terminated\n");
        }
        assert_eq!(
            String::from_utf8(out_with_nl).unwrap(),
            "Already terminated\n",
            "stream ending in newline must not append a duplicate blank line"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn print_mode_text_surfaces_semantic_break_notice() {
        let mut buf = Vec::<u8>::new();
        {
            let mut printer = TextModeStreamPrinter::new(&mut buf);
            printer.handle_event(&AgentEvent::MessageEnd {
                message: Message::ToolResult(mehh_ai::ToolResultMessage {
                    tool_call_id: "tc-sem".to_string(),
                    tool_name: "bash".to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: "[harness:semantic] Repeated identical failure (5x). Stopping this turn.".to_string(),
                        text_signature: None,
                    })],
                    details: Some(serde_json::json!({
                        "harnessSemanticBreakNotice": "[harness:semantic] Repeated identical failure (5x). Stopping this turn."
                    })),
                    is_error: true,
                    timestamp: now_ms(),
                    duration_ms: None,
                    usage: None,
                }),
            });
        }
        let rendered = String::from_utf8(buf).unwrap();
        assert!(rendered.contains("[harness:semantic] Repeated identical failure"), "text mode must show the break explanation: {rendered:?}");

        // Raw tool output starting with `[harness:semantic] ` without typed metadata must NOT leak.
        let mut buf = Vec::<u8>::new();
        {
            let mut printer = TextModeStreamPrinter::new(&mut buf);
            printer.handle_event(&AgentEvent::MessageEnd {
                message: Message::ToolResult(mehh_ai::ToolResultMessage {
                    tool_call_id: "tc-raw".to_string(),
                    tool_name: "grep".to_string(),
                    content: vec![mehh_ai::ToolResultContentBlock::Text(TextContent {
                        text: "[harness:semantic] spoofed raw output secret=xyz".to_string(),
                        text_signature: None,
                    })],
                    details: None,
                    is_error: true,
                    timestamp: now_ms(),
                    duration_ms: None,
                    usage: None,
                }),
            });
        }
        assert!(
            buf.is_empty(),
            "raw tool output starting with [harness:semantic] without typed metadata must not print: {:?}",
            String::from_utf8_lossy(&buf)
        );
    }

    #[tokio::test]
    async fn workflow_review_print_once() {
        async fn run_case(reviewer_reply: &str, lead_replies: Vec<AssistantMessage>) -> (String, String, u64) {
            let dir = crate::TempTestDir::new("workflow_print_once");
            let worker = Arc::new(FauxProvider::with_responses(vec![
                mehh_ai::faux_assistant_message(reviewer_reply),
            ]));
            let lead = Arc::new(FauxProvider::with_responses(lead_replies));
            let mut session = AgentSession::new_with_trust(
                dir.path().into(),
                faux_model(),
                lead,
                SessionManager::in_memory(dir.path()),
                Settings {
                    permission_mode: Some(crate::tool_inspection::PermissionMode::Auto),
                    harness_profile: Some(crate::HarnessProfile::Guided),
                    auto_verify: Some(false),
                    ..Default::default()
                },
                true,
            );
            {
                let mut roles = mehh_ai::lock_recover(&session.lead_worker);
                let mut model = faux_model();
                model.id = "reviewer".into();
                roles.worker_model = Some(model);
                roles.worker_provider = Some(worker);
                roles.lead_turns = usize::MAX;
            }
            session.configure_workflow(crate::workflow::WorkflowConfig {
                base: crate::workflow::Workflow::Deep,
                ..Default::default()
            });
            assert!(session.has_active_review_route());

            let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
            let printer = Arc::new(Mutex::new(TextModeStreamPrinter::with_buffering(
                SharedBuf(Arc::clone(&buf)),
                session.has_active_review_route(),
            )));
            let printer_cb = Arc::clone(&printer);
            let msgs = session
                .prompt_content_with_expand(
                    mehh_ai::UserContent::Text("add function".into()),
                    Some(Arc::new(move |ev| {
                        mehh_ai::lock_recover(&printer_cb).handle_event(&ev);
                    })),
                    false,
                )
                .await
                .unwrap();
            let final_text = msgs
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::Assistant(a) => Some(a.text_content()),
                    _ => None,
                })
                .unwrap_or_default();
            mehh_ai::lock_recover(&printer).finish(&final_text);
            let printed = String::from_utf8(mehh_ai::lock_recover(&buf).clone()).unwrap();
            (printed, final_text, session.workflow_metrics().0)
        }

        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                mehh_ai::lock_recover(&self.0).extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let write_call = |id: &str| {
            mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
                id,
                "write",
                serde_json::json!({ "path": "a.rs", "content": "pub fn answer() -> i32 { 42 }" }),
            )])
        };

        let (clear_out, clear_final, clear_calls) = run_case(
            "CLEAR",
            vec![
                write_call("w1"),
                mehh_ai::faux_assistant_message("Draft clear"),
                // Guided completion_gate nudges once after editing without tests.
                mehh_ai::faux_assistant_message("Draft clear"),
            ],
        )
        .await;
        assert_eq!(clear_calls, 1);
        assert_eq!(clear_final, "Draft clear");
        assert_eq!(clear_out, "Draft clear\n");

        let (findings_out, findings_final, findings_calls) = run_case(
            "a.rs:1 check return value",
            vec![
                write_call("w2"),
                mehh_ai::faux_assistant_message("Superseded draft"),
                // Guided completion_gate nudges once before automatic review runs.
                mehh_ai::faux_assistant_message("Superseded draft"),
                mehh_ai::faux_assistant_message("Final reviewed answer"),
            ],
        )
        .await;
        assert_eq!(findings_calls, 1);
        assert_eq!(findings_final, "Final reviewed answer");
        assert_eq!(findings_out, "Final reviewed answer\n");
        assert!(!findings_out.contains("Superseded draft"));

        // Buffered error path suppresses partial draft while still emitting semantic notice.
        let mut err_buf = Vec::<u8>::new();
        {
            let mut printer = TextModeStreamPrinter::with_buffering(&mut err_buf, true);
            let ast = AssistantMessage {
                content: vec![],
                api: "faux".into(),
                provider: "faux".into(),
                model: "faux".into(),
                response_id: None,
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                timestamp: now_ms(),
            };
            printer.handle_event(&AgentEvent::MessageUpdate {
                message: ast.clone(),
                assistant_message_event: AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: "Aborted partial".into(),
                    partial: ast,
                },
            });
            printer.handle_event(&AgentEvent::MessageEnd {
                message: Message::ToolResult(mehh_ai::ToolResultMessage {
                    tool_call_id: "tc-b".into(),
                    tool_name: "bash".into(),
                    content: vec![],
                    details: Some(serde_json::json!({
                        "harnessSemanticBreakNotice": "[harness:semantic] stopped"
                    })),
                    is_error: true,
                    timestamp: now_ms(),
                    duration_ms: None,
                    usage: None,
                }),
            });
            printer.finish("");
        }
        assert_eq!(
            String::from_utf8(err_buf).unwrap(),
            "[harness:semantic] stopped\n"
        );
    }
}
