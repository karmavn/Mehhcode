#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mehh_agent::AgentEvent;
use mehh_ai::{FauxProvider, KNOWN_PROVIDERS, faux_assistant_message, faux_model};
use mehh_coding_agent::{AgentSession, SessionManager, Settings};
use mehh_interactive::{
    InteractiveState, SelectorKind, SlashCommandOutcome, apply_agent_event, handle_slash_command,
    render_interactive_frame,
};
use mehh_tui::{Editor, MockTerminal, TuiRenderer, strip_ansi, visible_width};

static TUI_SEQ: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TempWorkspace {
    root: PathBuf,
    home: PathBuf,
    ws: PathBuf,
}

impl TempWorkspace {
    fn new(prefix: &str) -> Self {
        let seq = TUI_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "mehh_tui_e2e_{prefix}_{}_{}",
            std::process::id(),
            seq
        ));
        let home = root.join("home");
        let ws = home.join("ws");
        fs::create_dir_all(ws.join(".git")).expect("create temp tui workspace");
        Self { root, home, ws }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct IsolatedEnvGuard {
    saved: Vec<(String, Option<OsString>)>,
}

impl IsolatedEnvGuard {
    fn isolate(home: &PathBuf) -> Self {
        fs::create_dir_all(home).expect("create isolated home dir");
        let mut keys: Vec<String> = vec![
            "HOME".to_string(),
            "USERPROFILE".to_string(),
            "HOMEDRIVE".to_string(),
            "HOMEPATH".to_string(),
            "XDG_CONFIG_HOME".to_string(),
            "XDG_DATA_HOME".to_string(),
            "XDG_STATE_HOME".to_string(),
            "APPDATA".to_string(),
            "LOCALAPPDATA".to_string(),
            "GOOGLE_API_KEY".to_string(),
            "AWS_BEARER_TOKEN_BEDROCK".to_string(),
            "API_KEY".to_string(),
        ];
        for spec in KNOWN_PROVIDERS {
            let trimmed = spec.env_var.trim();
            if !trimmed.is_empty() && !keys.iter().any(|k| k == trimmed) {
                keys.push(trimmed.to_string());
            }
        }

        let mut seen = std::collections::HashSet::with_capacity(keys.len());
        keys.retain(|k| !k.is_empty() && seen.insert(k.clone()));

        let mut saved = Vec::with_capacity(keys.len());
        for key in keys {
            saved.push((key.clone(), std::env::var_os(&key)));
            unsafe {
                if key == "HOME" || key == "USERPROFILE" {
                    std::env::set_var(&key, home);
                } else {
                    std::env::remove_var(&key);
                }
            }
        }
        Self { saved }
    }
}

impl Drop for IsolatedEnvGuard {
    fn drop(&mut self) {
        for (key, val) in self.saved.drain(..).rev() {
            unsafe {
                match val {
                    Some(v) => std::env::set_var(&key, v),
                    None => std::env::remove_var(&key),
                }
            }
        }
    }
}

fn new_test_session(dir: &PathBuf) -> AgentSession {
    AgentSession::new(
        dir.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(dir),
        Settings::default(),
    )
}

fn has_unterminated_escape(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 >= bytes.len() {
                return true;
            }
            match bytes[i + 1] {
                b'[' => {
                    let mut j = i + 2;
                    while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j >= bytes.len() {
                        return true;
                    }
                    i = j + 1;
                    continue;
                }
                b']' => {
                    let mut j = i + 2;
                    let mut closed = false;
                    while j < bytes.len() {
                        if bytes[j] == 0x07 {
                            closed = true;
                            j += 1;
                            break;
                        }
                        if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                            closed = true;
                            j += 2;
                            break;
                        }
                        j += 1;
                    }
                    if !closed {
                        return true;
                    }
                    i = j;
                    continue;
                }
                b'P' | b'X' | b'^' | b'_' => {
                    let mut j = i + 2;
                    let mut closed = false;
                    while j < bytes.len() {
                        if bytes[j] == 0x07 {
                            closed = true;
                            j += 1;
                            break;
                        }
                        if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                            closed = true;
                            j += 2;
                            break;
                        }
                        j += 1;
                    }
                    if !closed {
                        return true;
                    }
                    i = j;
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        }
        i += 1;
    }
    false
}

fn assert_frame_invariants(lines: &[String], width: usize, height: usize) {
    assert_eq!(
        lines.len(),
        height,
        "frame line count {} must equal terminal height {height}",
        lines.len()
    );
    for (idx, line) in lines.iter().enumerate() {
        assert!(
            !line.contains('\r') && !line.contains('\n'),
            "row {idx} contains embedded CR/LF: {line:?}"
        );
        assert!(
            !has_unterminated_escape(line),
            "row {idx} contains unterminated escape sequence: {line:?}"
        );
        let raw_w = visible_width(line);
        assert!(
            raw_w <= width,
            "row {idx} ANSI visible_width exceeds viewport width {width} (got {raw_w}): {line:?}"
        );
        let clean = strip_ansi(line);
        let w = visible_width(&clean);
        assert!(
            w <= width,
            "row {idx} exceeds viewport width {width} (got {w}): '{clean}'"
        );
    }
}

fn render_to_mock(
    state: &InteractiveState,
    editor: &Editor,
    session: &AgentSession,
    renderer: &mut TuiRenderer,
    term: &mut MockTerminal,
) -> String {
    let (cols, rows) = (term.cols as usize, term.rows as usize);
    let lines = render_interactive_frame(state, editor, session, cols, rows);
    assert_frame_invariants(&lines, cols, rows);
    renderer
        .render_frame(term, lines.clone(), false)
        .expect("MockTerminal render_frame must succeed");
    lines
        .iter()
        .map(|l| strip_ansi(l))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn tui_renders_startup_and_conversation_turn_within_bounds() {
    let _env_lock = ENV_LOCK.lock().await;
    let ws = TempWorkspace::new("startup_turn");
    let _env = IsolatedEnvGuard::isolate(&ws.home);
    let session = new_test_session(&ws.ws);
    let mut state = InteractiveState::new(Vec::new(), &Settings::default());
    let editor = Editor::new().with_prefix("> ");
    let mut renderer = TuiRenderer::new();
    let mut term = MockTerminal::new(90, 28);

    let welcome = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(welcome.contains("Mehhcode"));
    assert!(welcome.contains("Faux Model"));

    let reply = faux_assistant_message("Đây là phản hồi tiếng Việt từ faux model.");
    apply_agent_event(&mut state, &AgentEvent::AgentStart);
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageStart {
            message: mehh_ai::Message::Assistant(reply.clone()),
        },
    );
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageEnd {
            message: mehh_ai::Message::Assistant(reply),
        },
    );
    apply_agent_event(
        &mut state,
        &AgentEvent::AgentEnd {
            messages: Vec::new(),
        },
    );

    let after = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(after.contains("phản hồi tiếng Việt"));
    assert!(!term.full_output().is_empty());
}

#[tokio::test]
async fn tui_slash_commands_update_state_and_render_cleanly() {
    let _env_lock = ENV_LOCK.lock().await;
    let ws = TempWorkspace::new("slash_cmds");
    let _env = IsolatedEnvGuard::isolate(&ws.home);

    let mut session = new_test_session(&ws.ws);
    let mut state = InteractiveState::new(Vec::new(), &Settings::default());
    let editor = Editor::new().with_prefix("> ");
    let mut renderer = TuiRenderer::new();
    let mut term = MockTerminal::new(100, 32);

    let help_out = handle_slash_command("/help", &mut session, &mut state, None).await;
    assert!(matches!(help_out, SlashCommandOutcome::Handled));
    let help_frame = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(
        help_frame.contains("/help") && help_frame.contains("Keybindings:"),
        "expected /help output in frame:\n{help_frame}"
    );

    let tools_out = handle_slash_command("/tools", &mut session, &mut state, None).await;
    assert!(matches!(tools_out, SlashCommandOutcome::Handled));
    let tools_frame = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(
        tools_frame.contains("Active tools") && tools_frame.contains("read"),
        "expected /tools output in frame:\n{tools_frame}"
    );

    let settings_out =
        handle_slash_command("/settings", &mut session, &mut state, None).await;
    assert!(matches!(settings_out, SlashCommandOutcome::Handled));
    assert_eq!(
        state.selector.as_ref().map(|s| s.kind),
        Some(SelectorKind::Settings)
    );
    let settings_frame = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(
        settings_frame.contains("Settings"),
        "expected Settings modal in frame:\n{settings_frame}"
    );
    state.close_modal();

    let mode_out = handle_slash_command("/mode", &mut session, &mut state, None).await;
    assert!(matches!(mode_out, SlashCommandOutcome::Handled));
    assert_eq!(
        state.selector.as_ref().map(|s| s.kind),
        Some(SelectorKind::Mode)
    );
    let mode_frame = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(
        mode_frame.contains("smart_approve") || mode_frame.contains("auto"),
        "expected mode picker options in frame:\n{mode_frame}"
    );
    state.close_modal();

    // With isolated empty HOME and cleared provider env vars, /model must not leak host credentials.
    let model_out = handle_slash_command("/model", &mut session, &mut state, None).await;
    assert!(matches!(model_out, SlashCommandOutcome::Handled));
    assert!(
        state.selector.is_some(),
        "/model should open a selector (Model or Connect redirect)"
    );
    assert!(
        state.items.iter().any(|item| matches!(
            item,
            mehh_interactive::TranscriptItem::System(msg)
                if msg.contains("No models available yet") || msg.contains("No provider connected yet")
        )),
        "expected disconnected-provider isolation on /model"
    );
    let model_frame = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(
        !model_frame.contains("✓ connected")
            && (model_frame.contains("Connect") || model_frame.contains("Anthropic")),
        "expected clean connect selector modal without host credentials on /model:\n{model_frame}"
    );
    state.close_modal();

    let clear_outcome =
        handle_slash_command("/clear", &mut session, &mut state, None).await;
    assert!(matches!(clear_outcome, SlashCommandOutcome::Handled));
    assert!(state.items.is_empty(), "/clear must empty transcript items");
    let cleared = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(cleared.contains("Mehhcode"));
}

#[tokio::test]
async fn tui_handles_resize_with_unicode_and_code_blocks() {
    let _env_lock = ENV_LOCK.lock().await;
    let ws = TempWorkspace::new("resize_unicode");
    let _env = IsolatedEnvGuard::isolate(&ws.home);
    let session = new_test_session(&ws.ws);
    let mut state = InteractiveState::new(Vec::new(), &Settings::default());
    let editor = Editor::new().with_prefix("> ");
    let mut renderer = TuiRenderer::new();
    let mut term = MockTerminal::new(120, 40);

    state.push_item(mehh_interactive::TranscriptItem::User(
        "Kiểm tra xuống dòng với tiếng Việt có dấu và ký tự rộng: 你好世界 🦀".to_string(),
    ));
    state.push_item(mehh_interactive::TranscriptItem::Assistant {
            thinking: "Phân tích bố cục...".to_string(),
            text: "Đoạn mã mẫu:\n```rust\nfn very_long_function_name_for_wrapping_check(param_one: usize, param_two: &str) -> usize { param_one + param_two.len() }\n```".to_string(),
        });

    for (cols, rows) in [(120u16, 40u16), (80, 24), (50, 16), (30, 10)] {
        term.cols = cols;
        term.rows = rows;
        renderer.reset();
        let frame = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
        assert!(!frame.is_empty(), "frame empty at {cols}x{rows}");
    }
}

#[tokio::test]
async fn tui_renders_tool_execution_lifecycle_without_overflow() {
    let _env_lock = ENV_LOCK.lock().await;
    let ws = TempWorkspace::new("tool_lifecycle");
    let _env = IsolatedEnvGuard::isolate(&ws.home);
    let session = new_test_session(&ws.ws);
    let mut state = InteractiveState::new(Vec::new(), &Settings::default());
    let editor = Editor::new().with_prefix("> ");
    let mut renderer = TuiRenderer::new();
    let mut term = MockTerminal::new(84, 24);

    let mut args = serde_json::Map::new();
    args.insert(
        "path".to_string(),
        serde_json::Value::String("crates/mehh-cli/src/main.rs".to_string()),
    );

    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionStart {
            tool_call_id: "call_e2e_1".to_string(),
            tool_name: "read".to_string(),
            args: args.clone(),
        },
    );
    let running = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(running.contains("read"));

    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionUpdate {
            tool_call_id: "call_e2e_1".to_string(),
            tool_name: "read".to_string(),
            args,
            partial_result: mehh_agent::AgentToolResult::text("line 1\nline 2\nline 3"),
        },
    );
    let mid = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(
        mid.contains("read") && mid.contains("line 1"),
        "mid frame missing tool output: {mid}"
    );

    apply_agent_event(
        &mut state,
        &AgentEvent::ToolExecutionEnd {
            tool_call_id: "call_e2e_1".to_string(),
            tool_name: "read".to_string(),
            result: mehh_agent::AgentToolResult::text("line 1\nline 2\nline 3\nline 4"),
            is_error: false,
            duration_ms: Some(12),
        },
    );
    let done = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(
        done.contains("read") && done.contains("12ms"),
        "done frame missing tool duration: {done}"
    );
}

#[tokio::test]
async fn cache_opt_available_skills_precedes_current_date_and_cwd() {
    let skills = vec![mehh_coding_agent::Skill {
        name: "my-skill".to_string(),
        description: "Deterministic skill description".to_string(),
        file_path: PathBuf::from(".mehh/skills/my-skill/SKILL.md"),
        base_dir: PathBuf::from(".mehh/skills/my-skill"),
        disable_model_invocation: false,
        root_dir: None,
    }];
    let prompt = mehh_coding_agent::build_system_prompt_with_skills_and_preloaded_context(
        std::path::Path::new("/tmp/ws"),
        None,
        None,
        &["read"],
        &skills,
        &[],
    );
    let skills_idx = prompt.find("<available_skills>").expect("skills section");
    let date_idx = prompt.find("<current_date>").expect("current_date section");
    let cwd_idx = prompt.find("<cwd>").expect("cwd section");
    assert!(
        skills_idx < date_idx && date_idx < cwd_idx,
        "static <available_skills> must precede dynamic <current_date> and <cwd>: {prompt}"
    );
}

#[tokio::test]
async fn cache_opt_proactive_compaction_anchors_on_provider_usage() {
    let entry = |id: &str, parent_id: Option<&str>, message: mehh_ai::Message| {
        mehh_coding_agent::SessionEntry {
            id: id.to_string(),
            parent_id: parent_id.map(str::to_string),
            timestamp: "2026-11-29T00:00:00Z".to_string(),
            kind: mehh_coding_agent::SessionEntryKind::Message { message },
        }
    };
    let u1 = mehh_ai::Message::User(mehh_ai::UserMessage {
        content: mehh_ai::UserContent::Text("short".to_string()),
        timestamp: mehh_ai::now_ms(),
    });
    let a1 = mehh_ai::Message::Assistant(mehh_ai::AssistantMessage {
        content: vec![mehh_ai::AssistantContentBlock::Text(
            mehh_ai::TextContent {
                text: "ok".to_string(),
                text_signature: None,
            },
        )],
        api: "anthropic-messages".to_string(),
        provider: "anthropic".to_string(),
        model: "claude-sonnet-4-5".to_string(),
        response_id: None,
        usage: mehh_ai::Usage {
            input: 5_000,
            output: 100,
            cache_read: 185_000,
            cache_write: 0,
            total_tokens: 190_100,
            cost: mehh_ai::UsageCost::default(),
        },
        stop_reason: mehh_ai::StopReason::Stop,
        error_message: None,
        timestamp: mehh_ai::now_ms(),
    });
    let u2 = mehh_ai::Message::User(mehh_ai::UserMessage {
        content: mehh_ai::UserContent::Text("follow-up".to_string()),
        timestamp: mehh_ai::now_ms(),
    });
    let e1 = entry("e1", None, u1.clone());
    let e2 = entry("e2", Some("e1"), a1.clone());
    let e3 = entry("e3", Some("e2"), u2.clone());
    let entries = vec![&e1, &e2, &e3];
    let msgs = vec![u1, a1, u2];

    let prep = mehh_coding_agent::prepare_proactive_compaction_for_budget(
        &entries,
        &msgs,
        mehh_coding_agent::ContextBudget {
            context_window: 200_000,
            overhead_tokens: 1_000,
            auto_compact_enabled: true,
        },
    );
    assert!(
        prep.is_some(),
        "provider-reported cache_read+input (190k) exceeds 200k-16k reserve even though chars/4 is tiny"
    );
}

struct DummyDeferredMcpTool(String);

#[async_trait::async_trait]
impl mehh_agent::AgentTool for DummyDeferredMcpTool {
    fn name(&self) -> &str {
        &self.0
    }
    fn description(&self) -> &str {
        "Dummy deferred MCP tool"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Map<String, serde_json::Value>,
        _cancel: tokio_util::sync::CancellationToken,
        _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
    ) -> Result<mehh_agent::AgentToolResult, String> {
        Ok(mehh_agent::AgentToolResult::text("ok"))
    }
}

#[tokio::test]
async fn cache_opt_on_session_switched_clears_dynamic_tools() {
    let _env_lock = ENV_LOCK.lock().await;
    let ws = TempWorkspace::new("session_switch_dyn_tools");
    let _env = IsolatedEnvGuard::isolate(&ws.home);

    let mut session = AgentSession::new_with_trust(
        ws.ws.clone(),
        faux_model(),
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&ws.ws),
        Settings::default(),
        true,
    );
    let tools_25: Vec<Arc<dyn mehh_agent::AgentTool>> = (0..25)
        .map(|i| Arc::new(DummyDeferredMcpTool(format!("mcp__srv__tool_{i}"))) as Arc<dyn mehh_agent::AgentTool>)
        .collect();
    session.enable_mcp_tools(tools_25);

    let catalog = session.deferred_catalog().expect("deferred catalog active");
    let (activated, missing) = catalog.activate_by_names(&["mcp__srv__tool_0".to_string()]);
    assert_eq!(activated, vec!["mcp__srv__tool_0".to_string()]);
    assert!(missing.is_empty());

    let (_u, _h, cfg_before) = session.prepare_prompt("turn 1");
    let dyn_before = cfg_before.dynamic_tools.expect("dynamic_tools wired");
    assert_eq!(mehh_ai::read_recover(&dyn_before).len(), 1);

    session.session.new_session().unwrap();
    session.on_session_switched();

    let (_u2, _h2, cfg_after) = session.prepare_prompt("new session turn");
    let dyn_after = cfg_after.dynamic_tools.expect("dynamic_tools wired");
    assert!(
        mehh_ai::read_recover(&dyn_after).is_empty(),
        "on_session_switched must clear activated dynamic_tools across sessions"
    );
    assert!(!catalog.search("tool_0", 5).is_empty());
}

#[tokio::test]
async fn cache_opt_worker_context_window_triggers_proactive_compaction() {
    let _env_lock = ENV_LOCK.lock().await;
    let ws = TempWorkspace::new("worker_ctx_window_compact");
    let _env = IsolatedEnvGuard::isolate(&ws.home);

    let mut lead = faux_model();
    lead.id = "lead-big".to_string();
    lead.context_window = 200_000;

    let mut worker = faux_model();
    worker.id = "worker-small".to_string();
    worker.context_window = 10_000;

    let mut session = AgentSession::new_with_trust(
        ws.ws.clone(),
        lead,
        Arc::new(FauxProvider::new()),
        SessionManager::in_memory(&ws.ws),
        Settings::default(),
        false,
    );
    {
        let mut lw = mehh_ai::lock_recover(&session.lead_worker);
        lw.worker_model = Some(worker);
        lw.worker_provider = Some(Arc::new(FauxProvider::new()));
        lw.lead_turns = 1;
        lw.current_turn_in_prompt = 1;
        assert!(lw.should_use_worker());
    }

    session
        .session
        .append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("x".repeat(36_000)),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();
    session
        .session
        .append_message(mehh_ai::Message::User(mehh_ai::UserMessage {
            content: mehh_ai::UserContent::Text("keep recent".to_string()),
            timestamp: mehh_ai::now_ms(),
        }))
        .unwrap();

    assert!(
        session.prepare_proactive_compaction().is_some(),
        "proactive compaction must use active Worker's 10k context window instead of Lead's 200k"
    );
}

#[tokio::test]
async fn cache_opt_tui_footer_counts_cached_tokens_and_renders_hit_rate() {
    let _env_lock = ENV_LOCK.lock().await;
    let ws = TempWorkspace::new("tui_footer_cache_hit");
    let _env = IsolatedEnvGuard::isolate(&ws.home);

    let session = new_test_session(&ws.ws);
    let mut state = InteractiveState::new(Vec::new(), &Settings::default());
    let mut ast = faux_assistant_message("cached reply");
    ast.usage = mehh_ai::Usage {
        input: 100,
        output: 50,
        cache_read: 800,
        cache_write: 100,
        total_tokens: 1050,
        cost: mehh_ai::UsageCost {
            input: 0.001,
            output: 0.002,
            cache_read: 0.0008,
            cache_write: 0.0012,
            total: 0.005,
        },
    };
    apply_agent_event(
        &mut state,
        &AgentEvent::MessageEnd {
            message: mehh_ai::Message::Assistant(ast),
        },
    );
    assert_eq!(state.total_input_tokens, 1000);
    assert_eq!(state.total_output_tokens, 50);

    let editor = Editor::new().with_prefix("> ");
    let mut renderer = TuiRenderer::new();
    // Wide terminal ensures the full cache hit-rate suffix fits without truncation.
    let mut term = MockTerminal::new(132, 24);
    let plain = render_to_mock(&state, &editor, &session, &mut renderer, &mut term);
    assert!(
        plain.contains("1.0k in (80% cache) / 50 out"),
        "expected cached hit percentage in footer: {plain}"
    );
}

#[tokio::test]
async fn tui_flushes_pending_osc52_sequences_through_terminal_between_frames() {
    let mut state = InteractiveState::new(Vec::new(), &Settings::default());
    let osc52 = mehh_coding_agent::clipboard::format_osc52("hello").expect("osc52 sequence");
    state.pending_terminal_sequences.push_back(osc52.clone());

    let mut term = MockTerminal::new(80, 24);
    mehh_interactive::flush_pending_terminal_sequences(&mut state, &mut term)
        .expect("flush pending terminal sequences");

    assert!(
        state.pending_terminal_sequences.is_empty(),
        "queued sequences must be drained after flushing"
    );
    assert_eq!(
        term.full_output(),
        osc52,
        "OSC 52 sequence must be written directly through Terminal::write"
    );
}
