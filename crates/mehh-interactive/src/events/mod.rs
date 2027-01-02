use super::*;

mod input;
mod signals;
mod tasks;

#[cfg(test)]
pub(super) use input::{
    apply_clipboard_content_with_tx, build_scoped_approval_rule, format_clipboard_file_tokens,
};

pub use signals::apply_agent_event;
#[cfg(test)]
pub(crate) use signals::apply_agent_event_in;
pub(crate) use signals::{AgentSignal, AutocompleteWarmResult};
#[cfg(test)]
pub(crate) use signals::{
    ManualCompactedPayload, ModelsDiscoveredPayload, OverflowCompactedPayload, ReadyForTurnPayload,
};
pub(super) use signals::{
    apply_autocomplete_warm_result, apply_signal_outcome, drain_agent_signals_report_async,
    extract_tool_error_preview_and_hint, format_tool_args_summary, handle_agent_signal_async,
    preprocess_prep_signal, SignalOutcome,
};
#[cfg(test)]
pub(super) use signals::{
    apply_agent_signal, apply_refreshed_session_key, drain_agent_signals, drain_agent_signals_async,
};

#[cfg(test)]
pub(super) use tasks::expand_prompt_with_files;
pub(super) use tasks::{expand_session_input_with_files_async, trigger_model_refresh};
#[cfg(test)]
pub(crate) use tasks::{
    cycle_active_setting_and_refresh, finish_mcp_reconnect_panicked_signal,
    finish_mcp_reconnect_signal, finish_mcp_sandbox_reconnect_panicked_signal,
    finish_mcp_sandbox_reconnect_signal, spawn_mcp_reconnect, spawn_mcp_resources,
    spawn_pending_mcp_reconnect, start_manual_compaction, start_overflow_compaction,
    start_tree_navigation, start_turn, start_turn_preparation,
    trigger_providers_model_refresh_with_registry,
};
#[cfg(not(test))]
pub(super) use tasks::trigger_providers_model_refresh_with_registry;
#[cfg(not(test))]
use tasks::{
    finish_mcp_reconnect_panicked_signal, finish_mcp_reconnect_signal,
    finish_mcp_sandbox_reconnect_panicked_signal, finish_mcp_sandbox_reconnect_signal,
    spawn_mcp_reconnect, spawn_mcp_resources, spawn_pending_mcp_reconnect, start_manual_compaction,
    start_tree_navigation, start_turn_preparation,
};
use tasks::spawn_oauth_login;

pub(super) use input::{
    handle_mouse_event_with_mcp,
    handle_non_approval_selector_key_with_mcp, handle_tool_approval_key, is_login_slash_command,
    is_undo_slash_command, matches_slash_command, prepare_editor_input, process_paste_after_drain,
    queue_busy_submission, scrub_sensitive_submission, PasteDispatch,
};
#[cfg(test)]
pub(crate) use input::append_prompt_history;
pub(crate) use input::{
    append_prompt_history_background, apply_modal_text_key, format_modal_input_tail,
    format_modal_text_display, format_queue_label, is_sensitive_prompt_entry, load_prompt_history,
    MODAL_TEXT_MAX_BYTES,
};
#[cfg(test)]
pub(crate) use input::{load_prompt_history_from, prompt_history_path};
#[cfg(test)]
pub(super) use input::{
    APPROVAL_MIN_DISPLAY_MS, handle_connect_input_paste, handle_interactive_paste,
    handle_mouse_event, handle_mouse_event_inner, handle_non_approval_selector_key,
};

pub(crate) fn dispatch_ui_toggle_hotkey(
    key_str: &str,
    keybindings: &Keybindings,
    state: &mut InteractiveState,
    session: &AgentSession,
) -> bool {
    if keybindings.matches(key_str, TuiAction::OpenInspector) {
        if !state.has_tool_approval() && state.selector.is_none() {
            state.inspector.open(InspectorTab::Agents, None);
        }
        true
    } else if keybindings.matches(key_str, TuiAction::ToggleToolOutput) {
        state.tools_expanded = !state.tools_expanded;
        true
    } else if keybindings.matches(key_str, TuiAction::ToggleThinking) {
        state.thinking_expanded = !state.thinking_expanded;
        true
    } else if keybindings.matches(key_str, TuiAction::OpenJobs) {
        crate::jobs::open(state, session);
        true
    } else if keybindings.matches(key_str, TuiAction::ToggleSideRail) {
        state.toggle_rail();
        true
    } else {
        false
    }
}

pub(crate) fn restore_pending_editor_text(
    state: &mut InteractiveState,
    editor: &mut Editor,
) -> bool {
    if let Some(orig) = state.pending_restore_editor_text.take() {
        if editor.is_empty() {
            editor.set_text(&orig);
            return true;
        }
    }
    false
}

pub(crate) fn sync_jobs_pasted(state: &mut InteractiveState, editor: &Editor) {
    if editor.is_empty() {
        state.jobs.pasted = false;
    }
}

fn render_and_mark_approval(
    state: &mut InteractiveState,
    editor: &mut Editor,
    last_editor_theme_gen: &mut u64,
    session: &AgentSession,
    terminal: &mut dyn Terminal,
    renderer: &mut TuiRenderer,
) -> std::io::Result<()> {
    crate::jobs::refresh(state, session);
    let _ = restore_pending_editor_text(state, editor);
    sync_jobs_pasted(state, editor);
    sync_editor_theme(editor, state, last_editor_theme_gen);
    state.prune_stale_tool_approval();
    let _ = flush_pending_terminal_sequences(state, terminal);
    render_now(state, editor, session, terminal, renderer)?;
    if state.selector.is_none()
        && state.scroll_offset > 0
        && state.last_max_scroll.load(Ordering::Relaxed) == 0
    {
        reset_scroll_to_bottom(state);
    }
    if state.has_tool_approval() && state.approval_first_rendered_at.is_none() {
        state.approval_first_rendered_at = Some(std::time::Instant::now());
    }
    Ok(())
}

fn sync_editor_theme(editor: &mut Editor, state: &InteractiveState, last_gen: &mut u64) {
    if *last_gen != state.theme_generation {
        editor.theme = state.theme.clone();
        *last_gen = state.theme_generation;
    }
}

fn restore_terminal_best_effort() {
    #[cfg(not(windows))]
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::DisableMouseCapture,
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableFocusChange,
        crossterm::cursor::Show,
        crossterm::terminal::LeaveAlternateScreen
    );
    #[cfg(windows)]
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::DisableMouseCapture,
        crossterm::cursor::Show,
        crossterm::terminal::LeaveAlternateScreen
    );
    let _ = crossterm::terminal::disable_raw_mode();
}

static ACTIVE_INTERACTIVE_TERMINALS: AtomicUsize = AtomicUsize::new(0);
static PANIC_HOOK_ONCE: std::sync::Once = std::sync::Once::new();

pub(super) fn should_restore_terminal_on_panic_active() -> bool {
    ACTIVE_INTERACTIVE_TERMINALS.load(Ordering::Acquire) > 0
}

pub(crate) fn reset_scroll_to_bottom(state: &mut InteractiveState) {
    state.scroll_offset = 0;
    state.scroll_anchor.store(0, Ordering::Relaxed);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BusySubmitOutcome {
    Local,
    NotBusy,
    Queued,
    Rejected,
}

pub(crate) async fn handle_busy_submit_or_notice(
    trimmed: &str,
    force_follow_up: bool,
    turn_running: bool,
    background_busy: bool,
    session: &AgentSession,
    state: &mut InteractiveState,
) -> BusySubmitOutcome {
    let pasted = std::mem::take(&mut state.jobs.pasted);
    if !force_follow_up && (matches_slash_command(trimmed, "/diff")
        || matches_slash_command(trimmed, "/inspect"))
    {
        let cmd = if matches_slash_command(trimmed, "/diff") {
            "/diff"
        } else {
            "/inspect"
        };
        if pasted {
            state.jobs.pasted = true;
            state.push_item(TranscriptItem::System(format!(
                "Pasted {cmd} is ignored; type {cmd} directly."
            )));
            return BusySubmitOutcome::Rejected;
        }
        if state.has_tool_approval() {
            state.push_item(TranscriptItem::System(format!(
                "Resolve the pending tool approval before running {cmd}."
            )));
            return BusySubmitOutcome::Rejected;
        }
        if state.selector.is_some() {
            state.push_item(TranscriptItem::System(format!(
                "Close the open panel before running {cmd}."
            )));
            return BusySubmitOutcome::Rejected;
        }
        crate::commands::inspect_command(trimmed, state);
        return BusySubmitOutcome::Local;
    }
    if !force_follow_up && matches_slash_command(trimmed, "/queue") {
        if pasted {
            state.jobs.pasted = true;
            state.push_item(TranscriptItem::System(
                "Pasted /queue is ignored; type /queue directly.".to_string(),
            ));
            return BusySubmitOutcome::Rejected;
        }
        if state.has_tool_approval() {
            state.push_item(TranscriptItem::System(
                "Resolve the pending tool approval before running /queue.".to_string(),
            ));
            return BusySubmitOutcome::Rejected;
        }
        let arg = trimmed.trim()[6..].trim();
        let notice = crate::commands::queue_command(session, (!arg.is_empty()).then_some(arg));
        state.push_item(TranscriptItem::System(notice));
        return BusySubmitOutcome::Local;
    }
    if !force_follow_up && matches_slash_command(trimmed, "/jobs") {
        if pasted {
            state.jobs.pasted = true;
            state.push_item(TranscriptItem::System(
                "Pasted /jobs is ignored; type /jobs directly.".to_string(),
            ));
            return BusySubmitOutcome::Rejected;
        }
        if state.has_tool_approval() {
            state.push_item(TranscriptItem::System(
                "Resolve the pending tool approval before running /jobs.".to_string(),
            ));
            return BusySubmitOutcome::Rejected;
        }
        let arg = trimmed.trim()[5..].trim();
        if !arg.is_empty() {
            state.push_item(TranscriptItem::System("Usage: /jobs".to_string()));
            return BusySubmitOutcome::Local;
        }
        crate::jobs::open(state, session);
        return BusySubmitOutcome::Local;
    }
    if turn_running {
        return if queue_busy_submission(trimmed, force_follow_up, session, state).await {
            BusySubmitOutcome::Queued
        } else {
            state.jobs.pasted = pasted;
            BusySubmitOutcome::Rejected
        };
    }
    if background_busy {
        state.jobs.pasted = pasted;
        state.push_item(TranscriptItem::System(
            "Wait for the current background operation to finish before submitting.".to_string(),
        ));
        return BusySubmitOutcome::Rejected;
    }
    if (state.mcp_connecting
        || state.pending_mcp_reconnect.is_some()
        || state.mcp_reconnect_handle.is_some())
        && state.pending_startup_prompt.is_some()
    {
        state.jobs.pasted = pasted;
        state.push_item(TranscriptItem::System(
            "Wait for the initial MCP connection before submitting another prompt.".to_string(),
        ));
        return BusySubmitOutcome::Rejected;
    }
    if force_follow_up {
        state.jobs.pasted = pasted;
    }
    BusySubmitOutcome::NotBusy
}

pub(super) struct ScopedPanicHook {
    registered_terminal: bool,
    #[cfg(test)]
    restore: Option<Box<dyn FnOnce() + Send>>,
}

impl ScopedPanicHook {
    fn install() -> Self {
        PANIC_HOOK_ONCE.call_once(|| {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if should_restore_terminal_on_panic_active() {
                    restore_terminal_best_effort();
                }
                prev(info);
            }));
        });
        ACTIVE_INTERACTIVE_TERMINALS.fetch_add(1, Ordering::AcqRel);
        Self {
            registered_terminal: true,
            #[cfg(test)]
            restore: None,
        }
    }

    #[cfg(test)]
    pub(super) fn with_restore<F: FnOnce() + Send + 'static>(restore: F) -> Self {
        Self {
            registered_terminal: false,
            restore: Some(Box::new(restore)),
        }
    }
}

impl Drop for ScopedPanicHook {
    fn drop(&mut self) {
        if self.registered_terminal {
            ACTIVE_INTERACTIVE_TERMINALS.fetch_sub(1, Ordering::AcqRel);
        }
        #[cfg(test)]
        if !std::thread::panicking() {
            if let Some(restore) = self.restore.take() {
                restore();
            }
        }
    }
}

struct InputReaderGuard {
    stop: Arc<std::sync::atomic::AtomicBool>,
    rx: Option<tokio::sync::mpsc::Receiver<crossterm::event::Event>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl InputReaderGuard {
    fn rx_mut(&mut self) -> Option<&mut tokio::sync::mpsc::Receiver<crossterm::event::Event>> {
        self.rx.as_mut()
    }
}

impl Drop for InputReaderGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.rx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct TaskAbortGuard {
    handles: Vec<tokio::task::AbortHandle>,
}

impl TaskAbortGuard {
    fn new() -> Self {
        Self {
            handles: Vec::new(),
        }
    }

    fn has_pending(&self) -> bool {
        self.handles.iter().any(|h| !h.is_finished())
    }

    fn push(&mut self, handle: tokio::task::AbortHandle) {
        self.handles.retain(|h| !h.is_finished());
        self.handles.push(handle);
    }

    fn abort_all(&mut self) {
        for handle in self.handles.drain(..) {
            handle.abort();
        }
    }
}

impl Drop for TaskAbortGuard {
    fn drop(&mut self) {
        self.abort_all();
    }
}

#[cfg(test)]
pub(super) fn apply_mcp_refresh_report(
    report: mehh_coding_agent::mcp_manager::McpRefreshReport,
    tools: Vec<Arc<dyn AgentTool>>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    apply_mcp_refresh_report_with_policy(
        report,
        tools,
        mehh_coding_agent::McpDeferralPolicy::default(),
        session,
        state,
    );
}

pub(super) fn apply_mcp_refresh_report_with_policy(
    report: mehh_coding_agent::mcp_manager::McpRefreshReport,
    tools: Vec<Arc<dyn AgentTool>>,
    policy: mehh_coding_agent::McpDeferralPolicy,
    session: &mut AgentSession,
    state: &mut InteractiveState,
) {
    if report.changed {
        sync_mcp_tools_with_policy(session, tools, policy);
        state.push_item(TranscriptItem::System(
            "MCP tools updated via tools/list_changed.".to_string(),
        ));
    }
    for err in report.errors {
        state.push_item(TranscriptItem::System(format!(
            "Warning: MCP tool refresh failed: {err}"
        )));
    }
}

pub(super) fn should_handle_transcript_scroll(editor: &Editor, key_str: &str) -> bool {
    !(editor.autocomplete.is_some() && matches!(key_str, "pageup" | "pagedown"))
}

#[cfg(test)]
pub(super) fn sync_autocomplete_on_editor_none(
    editor: &mut Editor,
    key_str: &str,
    session: &AgentSession,
    state: &InteractiveState,
) {
    if editor.autocomplete.is_some()
        && !matches!(key_str, "up" | "down" | "pageup" | "pagedown")
    {
        let current_text = editor.text();
        update_autocomplete_with_context(
            editor,
            &current_text,
            &session.cwd,
            Some(session),
            session
                .settings
                .theme
                .as_deref()
                .or(Some(state.theme.name.as_str())),
        );
    }
}

pub(super) fn sync_autocomplete_on_editor_none_with_tx(
    editor: &mut Editor,
    key_str: &str,
    session: &AgentSession,
    state: &mut InteractiveState,
    agent_tx: Option<&tokio::sync::mpsc::UnboundedSender<AgentSignal>>,
) {
    if editor.autocomplete.is_some()
        && !matches!(key_str, "up" | "down" | "pageup" | "pagedown")
    {
        update_autocomplete_for_state(editor, session, state, agent_tx);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NonBuiltinSlashAction {
    PassThrough,
    SendLiteral(String),
    RejectUnknownCommand {
        cmd: String,
        suggestion: Option<&'static str>,
    },
}

pub(crate) fn classify_non_builtin_slash_submission(
    trimmed: &str,
    session: &AgentSession,
) -> NonBuiltinSlashAction {
    if let Some(rest) = trimmed.strip_prefix("//") {
        return NonBuiltinSlashAction::SendLiteral(format!("/{rest}"));
    }
    if !trimmed.starts_with('/') {
        return NonBuiltinSlashAction::PassThrough;
    }
    let cmd_token = trimmed.split_whitespace().next().unwrap_or("");
    let after_slash = &cmd_token[1..];
    if after_slash.is_empty() || after_slash.contains('/') {
        return NonBuiltinSlashAction::PassThrough;
    }
    if let Some(prefix) = after_slash.get(.."skill:".len()) {
        if prefix.eq_ignore_ascii_case("skill:") {
            let skill_name = &after_slash["skill:".len()..];
            if session
                .skills
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(skill_name))
            {
                return NonBuiltinSlashAction::PassThrough;
            }
        }
    }
    if session
        .prompt_templates
        .iter()
        .any(|t| t.name.eq_ignore_ascii_case(after_slash))
    {
        return NonBuiltinSlashAction::PassThrough;
    }
    let candidates = super::commands::builtin_slash_command_names();
    let suggestion = mehh_tui::suggest_closest(cmd_token, &candidates);
    NonBuiltinSlashAction::RejectUnknownCommand {
        cmd: cmd_token.to_string(),
        suggestion,
    }
}

pub(crate) fn retry_images(state: &InteractiveState) -> Vec<mehh_ai::ImageContent> {
    state
        .last_prompt_content
        .as_ref()
        .map(|(_, blocks)| {
            blocks
                .iter()
                .filter_map(|b| match b {
                    UserContentBlock::Image(img) => Some(img.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn prepare_retry_submission(
    state: &InteractiveState,
) -> Result<(String, String, bool), &'static str> {
    if let Some((ref content_text, ref blocks)) = state.last_prompt_content {
        if blocks.iter().any(|b| matches!(b, UserContentBlock::Image(_))) {
            // Replay already-expanded image/text turns directly so `@file` images
            // are never duplicated and pasted clipboard images are preserved.
            let text = content_text.trim();
            return Ok((text.to_string(), text.to_string(), false));
        }
    }
    if let Some(ref text) = state.last_prompt_text {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Ok((
                trimmed.to_string(),
                trimmed.to_string(),
                state.last_prompt_expand_input,
            ));
        }
    }
    if let Some((ref text, _)) = state.last_prompt_content {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            // Content was already expanded during the original turn prep, so
            // it must never be re-expanded on replay.
            return Ok((trimmed.to_string(), trimmed.to_string(), false));
        }
    }
    Err("Nothing to retry yet.")
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_foreground_prompt(
    trimmed: String,
    submitted: String,
    expand_input: bool,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    editor: &mut Editor,
    last_editor_theme_gen: &mut u64,
    mcp_manager: Option<&mut mehh_coding_agent::mcp_manager::McpManager>,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    turn_running: &mut bool,
    terminal: &mut dyn Terminal,
    renderer: &mut TuiRenderer,
) -> std::io::Result<bool> {
    if !mehh_coding_agent::provider_allows_missing_api_key(&session.model)
        && session.api_key.is_none()
        && state.connected_provider_count == 0
    {
        editor.set_text(&submitted);
        state.push_item(TranscriptItem::System(
            "No provider connected yet. Connect a provider first:".to_string(),
        ));
        open_connect_provider_selector(session, state);
        render_and_mark_approval(state, editor, last_editor_theme_gen, session, terminal, renderer)?;
        return Ok(false);
    }
    if state.mcp_connecting
        || state.pending_mcp_reconnect.is_some()
        || state.mcp_reconnect_handle.is_some()
    {
        state.pending_startup_prompt = Some((trimmed, submitted, expand_input));
        state.begin_busy_operation(if state.mcp_connecting {
            "Connecting MCP servers..."
        } else {
            "Reconnecting MCP servers..."
        });
        render_and_mark_approval(state, editor, last_editor_theme_gen, session, terminal, renderer)?;
        return Ok(false);
    }
    let mcp_refresh_targets = mcp_manager
        .filter(|mgr| mgr.take_tools_dirty())
        .map(|mgr| mgr.snapshot_tool_refresh_targets());
    launch_foreground_turn_with_expand(
        trimmed,
        submitted,
        expand_input,
        session,
        state,
        mcp_refresh_targets,
        agent_tx,
        turn_running,
    )
    .await;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn launch_foreground_turn_with_expand(
    trimmed: String,
    submitted: String,
    expand_input: bool,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    mcp_refresh_targets: Option<Vec<mehh_coding_agent::mcp_manager::McpToolRefreshTarget>>,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    turn_running: &mut bool,
) {
    reset_scroll_to_bottom(state);
    let extra_images = std::mem::take(&mut state.pending_images);
    state.pending_restore_images = extra_images.clone();
    let display_user = if trimmed.is_empty() && !extra_images.is_empty() {
        format!(
            "[{} image{} attached]",
            extra_images.len(),
            if extra_images.len() == 1 { "" } else { "s" }
        )
    } else {
        trimmed.clone()
    };
    state.push_item(TranscriptItem::User(display_user));
    state.last_prompt_text = (!trimmed.is_empty()).then(|| trimmed.clone());
    state.last_prompt_expand_input = expand_input;
    state.last_prompt_content = None;
    state.overflow_retry_streak = 0;
    state.begin_busy_operation("Preparing turn...");
    if let Some(old) = state.fg_op_handle.take() {
        old.abort();
    }
    state.active_fg_op_gen = state.active_fg_op_gen.wrapping_add(1);
    state.fg_prep_had_mcp_refresh = mcp_refresh_targets.is_some();
    match session.prune_oversized_old_tool_results_async().await {
        Ok(true) => state.invalidate_context_tokens(),
        Ok(false) => {}
        Err(e) => {
            state.push_item(TranscriptItem::System(format!(
                "Warning: failed to prune old tool results: {e}"
            )));
        }
    }
    state.fg_op_handle = Some(start_turn_preparation(
        session,
        state.active_fg_op_gen,
        trimmed,
        submitted,
        expand_input,
        session.cwd.clone(),
        mcp_refresh_targets,
        state.auth_file.as_deref(),
        extra_images,
        agent_tx,
    ));
    *turn_running = true;
}

/// Restores stashed `/retry` draft images ahead of any newly pasted images under the 32 MiB cap.
pub(crate) fn restore_deferred_retry_draft_images(state: &mut InteractiveState) {
    if let Some(draft) = state.deferred_retry_draft_images.take() {
        let dropped = state.restore_pending_images(draft);
        if dropped > 0 {
            state.push_item(TranscriptItem::System(format!(
                "Warning: {dropped} restored clipboard image(s) exceeded the 32 MiB limit."
            )));
        }
    }
}

/// Launches a deferred `pending_startup_prompt` only after initial startup MCP and any follow-up
/// MCP reconnect finish cleanly and no foreground turn is already active.
pub(crate) async fn maybe_launch_pending_startup_prompt(
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    turn_running: &mut bool,
) -> bool {
    if state.mcp_connecting
        || state.pending_mcp_reconnect.is_some()
        || state.mcp_reconnect_handle.is_some()
        || *turn_running
    {
        return false;
    }
    let Some((trimmed, submitted, expand_input)) = state.pending_startup_prompt.take() else {
        return false;
    };
    launch_foreground_turn_with_expand(
        trimmed,
        submitted,
        expand_input,
        session,
        state,
        None,
        agent_tx,
        turn_running,
    )
    .await;
    restore_deferred_retry_draft_images(state);
    true
}

pub(crate) async fn apply_startup_mcp_signal(
    completion: (u64, Result<McpManager, String>),
    mcp_slot: &mut Option<McpManager>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    turn_running: &mut bool,
) {
    let (generation, result) = completion;
    if generation != state.startup_mcp_generation {
        if let Ok(mgr) = result {
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(3), mgr.close_all()).await;
            });
        }
        return;
    }
    state.mcp_connecting = false;
    let startup_snapshot = state.startup_mcp_sandbox_snapshot.take();
    let needs_reload = std::mem::take(&mut state.startup_mcp_reload_requested);
    match result {
        Ok(mut mgr) => {
            let sandbox_changed = startup_snapshot
                .as_ref()
                .is_some_and(|snap| *snap != session.sandbox_mcp_state_snapshot());
            let mut reload_queued = false;
            if needs_reload {
                match mgr.reload_configs_from_disk().await {
                    Ok(has_servers) => {
                        if has_servers {
                            state.queue_mcp_reconnect(
                                crate::state::PendingMcpReconnect::FullReload,
                            );
                            reload_queued = true;
                        }
                    }
                    Err(e) => {
                        state.push_item(TranscriptItem::System(format!(
                            "Warning: MCP config reload failed after startup: {e}"
                        )));
                    }
                }
            }
            if !reload_queued && sandbox_changed && mgr.has_sandbox_affected_servers() {
                state.queue_mcp_reconnect(
                    crate::state::PendingMcpReconnect::Sandbox { announce: true },
                );
                reload_queued = true;
            }
            if reload_queued {
                sync_mcp_tools(session, Vec::new());
                state.mcp_summaries = mgr.summaries().to_vec();
                if state.pending_startup_prompt.is_some() {
                    state.begin_busy_operation("Reconnecting MCP servers...");
                }
            } else {
                state.mcp_summaries = mgr.summaries().to_vec();
                sync_mcp_tools_with_policy(session, mgr.tools().to_vec(), mgr.deferral_policy());
                for summary in mgr.summaries() {
                    if let Some(ref err) = summary.error {
                        state.push_item(TranscriptItem::System(format!(
                            "Warning: MCP server '{}' failed to connect: {}",
                            summary.server, err
                        )));
                    }
                }
            }
            *mcp_slot = Some(mgr);
        }
        Err(err) => {
            state.push_item(TranscriptItem::System(format!(
                "Warning: MCP startup failed: {err}"
            )));
        }
    }
    maybe_launch_pending_startup_prompt(session, state, agent_tx, turn_running).await;
}

struct McpManagerSlot<'a>(&'a mut Option<McpManager>);

impl McpManagerSlot<'_> {
    fn as_deref(&self) -> Option<&McpManager> {
        self.0.as_ref()
    }

    fn as_deref_mut(&mut self) -> Option<&mut McpManager> {
        self.0.as_mut()
    }

    async fn apply_startup_result(
        &mut self,
        completion: (u64, Result<McpManager, String>),
        session: &mut AgentSession,
        state: &mut InteractiveState,
        agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
        turn_running: &mut bool,
    ) {
        apply_startup_mcp_signal(
            completion,
            self.0,
            session,
            state,
            agent_tx,
            turn_running,
        )
        .await;
    }

    async fn drain_pending_startup(
        &mut self,
        session: &mut AgentSession,
        state: &mut InteractiveState,
        agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
        turn_running: &mut bool,
    ) {
        if let Some(completion) = state.pending_startup_mcp.take() {
            self.apply_startup_result(
                completion,
                session,
                state,
                agent_tx,
                turn_running,
            )
            .await;
        }
    }
}

pub(super) async fn handle_mcp_reconnect_signal(
    sig: AgentSignal,
    mcp_manager: Option<&mut McpManager>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    turn_running: &mut bool,
) -> std::result::Result<(), AgentSignal> {
    match sig {
        AgentSignal::McpReconnected {
            generation,
            outcomes,
        } => {
            finish_mcp_reconnect_signal(generation, outcomes, mcp_manager, session, state).await;
            maybe_launch_pending_startup_prompt(session, state, agent_tx, turn_running).await;
            Ok(())
        }
        AgentSignal::McpReconnectPanicked { generation } => {
            finish_mcp_reconnect_panicked_signal(generation, state);
            maybe_launch_pending_startup_prompt(session, state, agent_tx, turn_running).await;
            Ok(())
        }
        AgentSignal::McpSandboxReconnected {
            generation,
            outcomes,
        } => {
            finish_mcp_sandbox_reconnect_signal(generation, outcomes, mcp_manager, session, state)
                .await;
            maybe_launch_pending_startup_prompt(session, state, agent_tx, turn_running).await;
            Ok(())
        }
        AgentSignal::McpSandboxReconnectPanicked {
            generation,
            servers,
        } => {
            finish_mcp_sandbox_reconnect_panicked_signal(
                generation,
                servers,
                mcp_manager,
                session,
                state,
            )
            .await;
            maybe_launch_pending_startup_prompt(session, state, agent_tx, turn_running).await;
            Ok(())
        }
        other => Err(other),
    }
}

#[allow(clippy::too_many_arguments)]
async fn drain_signals_before_input(
    agent_rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentSignal>,
    session: &mut AgentSession,
    state: &mut InteractiveState,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    mcp_manager: &mut McpManagerSlot<'_>,
    background_tasks: &mut TaskAbortGuard,
    turn_running: &mut bool,
    background_busy: &mut bool,
) -> (bool, bool) {
    let drained_any = drain_agent_signals_report_async(
        agent_rx,
        session,
        state,
        agent_tx,
        mcp_manager.as_deref_mut(),
        turn_running,
        background_busy,
    )
    .await;
    for handle in state.pending_bg_handles.drain(..) {
        background_tasks.push(handle);
    }
    mcp_manager
        .drain_pending_startup(session, state, agent_tx, turn_running)
        .await;
    let reconnected = drain_pending_mcp_reconnect(
        state,
        mcp_manager.as_deref_mut(),
        session,
        agent_tx,
        background_tasks,
    )
    .await;
    let launched =
        maybe_launch_pending_startup_prompt(session, state, agent_tx, turn_running).await;
    (drained_any, reconnected || launched)
}

pub(crate) async fn handle_cycle_model_hotkey(
    session: &mut AgentSession,
    state: &mut InteractiveState,
    busy: bool,
) {
    if busy || state.is_busy {
        state.push_item(TranscriptItem::System(
            "Cannot switch models while a turn is running.".to_string(),
        ));
        return;
    }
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
                state.push_item(TranscriptItem::System(format!(
                    "Failed to resolve provider credentials: {e}"
                )));
            } else {
                session.record_model_change(&prev_model.provider, &prev_model.id);
                refresh_connected_state(session, state);
                let msg = format!("Switched model to {} ({})", m.name, m.provider);
                state.status = Some(msg.clone());
                state.push_item(TranscriptItem::System(msg));
            }
        }
        Ok(None) => {
            state.status = Some(
                "No scoped models configured (pass --models to enable Alt+M cycling).".to_string(),
            );
        }
        Err(e) => {
            state.push_item(TranscriptItem::System(format!(
                "Failed to cycle model: {e}"
            )));
        }
    }
}

/// Runs interactive TUI mode, reusing a preloaded `ModelRegistry` from CLI startup when available.
pub async fn run_interactive_mode_with_registry(
    session: &mut AgentSession,
    mcp_summaries: &[McpConnectionSummary],
    mcp_manager: &mut Option<McpManager>,
    connect_mcp_on_startup: bool,
    startup_registry: Option<mehh_coding_agent::models_config::ModelRegistry>,
) -> anyhow::Result<()> {
    run_interactive_mode_inner(
        session,
        mcp_summaries,
        McpManagerSlot(mcp_manager),
        connect_mcp_on_startup,
        startup_registry,
    )
    .await
}

async fn run_interactive_mode_inner(
    session: &mut AgentSession,
    mcp_summaries: &[McpConnectionSummary],
    mut mcp_manager: McpManagerSlot<'_>,
    connect_mcp_on_startup: bool,
    startup_registry: Option<mehh_coding_agent::models_config::ModelRegistry>,
) -> anyhow::Result<()> {
    let _panic_hook = ScopedPanicHook::install();
    let mut terminal = CrosstermTerminal::new()?;
    // CrosstermTerminal hides the hardware cursor and enters the alternate screen.
    let mut renderer = TuiRenderer::new();
    let mut state = Box::new(InteractiveState::new_with_theme_policy(
        mcp_summaries.to_vec(), &session.settings, session.builtin_themes_only(),
    ));
    super::state::sync_state_from_session(&mut state, session);
    let mut editor = Editor::new()
        .with_prefix(" ❯ ")
        .with_placeholder("Ask Mehhcode…")
        .with_theme(state.theme.clone());
    if !session.no_session() {
        editor.set_history(load_prompt_history());
    }
    let mut last_editor_theme_gen = state.theme_generation;
    if state.auth_file.is_some() || state.models_file.is_some() {
        session.set_config_paths(state.auth_file.clone(), state.models_file.clone());
    }
    let mut keybindings = state.keybindings.clone();

    // Background input reader thread with cooperative stop flag so exiting
    // interactive mode never leaks a permanently blocked read thread.
    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<crossterm::event::Event>(128);
    let reader_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader_stop_bg = reader_stop.clone();
    let reader_handle = std::thread::spawn(move || {
        let mut paste_burst = PasteBurst::new();
        let mut burst_out = Vec::with_capacity(8);
        while !reader_stop_bg.load(Ordering::Relaxed) {
            let now = std::time::Instant::now();
            let poll_timeout = match paste_burst.next_flush_deadline() {
                Some(deadline) => {
                    if now >= deadline {
                        burst_out.clear();
                        paste_burst.flush_if_due_into(now, &mut burst_out);
                        for emitted in burst_out.drain(..) {
                            if event_tx.blocking_send(emitted).is_err() {
                                return;
                            }
                        }
                        paste_burst
                            .next_flush_deadline()
                            .map(|d| d.saturating_duration_since(now))
                            .unwrap_or_else(|| Duration::from_millis(25))
                            .min(Duration::from_millis(25))
                    } else {
                        deadline
                            .saturating_duration_since(now)
                            .min(Duration::from_millis(25))
                    }
                }
                None => Duration::from_millis(25),
            };
            match crossterm::event::poll(poll_timeout) {
                Ok(true) => match crossterm::event::read() {
                    Ok(evt) => {
                        burst_out.clear();
                        paste_burst.on_event_into(evt, std::time::Instant::now(), &mut burst_out);
                        for emitted in burst_out.drain(..) {
                            if event_tx.blocking_send(emitted).is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                },
                Ok(false) => {
                    if paste_burst.next_flush_deadline().is_some() {
                        burst_out.clear();
                        paste_burst.flush_if_due_into(std::time::Instant::now(), &mut burst_out);
                        for emitted in burst_out.drain(..) {
                            if event_tx.blocking_send(emitted).is_err() {
                                return;
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    let mut reader_guard = InputReaderGuard {
        stop: reader_stop,
        rx: Some(event_rx),
        handle: Some(reader_handle),
    };
    let mut background_tasks = TaskAbortGuard::new();
    let mut startup_mcp_handle: Option<tokio::task::JoinHandle<()>> = None;

    // Agent event channel. The extra sender keeps the channel open between turns.
    let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentSignal>();
    let _agent_keepalive = agent_tx.clone();

    let approval_broker = Arc::new(
        InteractiveApprovalBroker::new(agent_tx.clone())
            .with_active_cancel(session.active_cancel_slot()),
    );
    session.set_approval_handler(Some(approval_broker));

    let mut tick_interval = tokio::time::interval(Duration::from_millis(80));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut turn_running = false;
    let mut background_busy = false;
    let mut wheel_accelerator = WheelScrollAccelerator::default();
    let mut deferred_event: Option<crossterm::event::Event> = None;

    // Sync thinking and provider onboarding before the first frame
    let startup_reg = match startup_registry {
        Some(reg) => reg,
        None => {
            let (reg, warn) = load_interactive_registry(&state);
            if let Some(w) = warn {
                state.push_item(TranscriptItem::System(w));
            }
            reg
        }
    };
    state.set_cached_custom_providers_from_registry(&startup_reg);
    let is_faux_provider = session.model.provider.eq_ignore_ascii_case("faux");
    let has_direct_or_ambient_auth = mehh_coding_agent::provider_allows_missing_api_key(&session.model)
        || session.api_key.is_some();
    if has_direct_or_ambient_auth {
        state.connected_provider_count = usize::from(!is_faux_provider);
        session.sync_thinking_for_model(false);
        let clean_provider = session.model.provider.trim().to_ascii_lowercase();
        let now_ms = mehh_ai::now_ms();
        if !clean_provider.is_empty()
            && startup_reg.provider_needs_discovery_refresh(&clean_provider, now_ms)
        {
            trigger_providers_model_refresh_with_registry(
                vec![clean_provider],
                &startup_reg,
                session,
                &mut state,
                false,
                &agent_tx,
            );
            state.discovery_is_background_auto = state.discovery_status.is_some();
        }
    } else {
        let (startup_connected, startup_auth_err) =
            connected_providers_with_session(session, &state, &startup_reg);
        state.connected_provider_count = startup_connected
            .iter()
            .filter(|p| !p.provider_id.eq_ignore_ascii_case("faux"))
            .count();
        session.sync_thinking_for_model(false);
        if state.connected_provider_count == 0 {
            super::commands::open_connect_provider_selector_with(
                session,
                &mut state,
                &startup_reg,
                &startup_connected,
                startup_auth_err,
            );
        } else {
            let now_ms = mehh_ai::now_ms();
            let mut stale_providers: Vec<String> = Vec::new();
            let mut push_if_stale = |prov: &str| {
                let clean = prov.trim().to_ascii_lowercase();
                if !clean.is_empty()
                    && startup_reg.provider_needs_discovery_refresh(&clean, now_ms)
                    && !stale_providers
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(&clean))
                {
                    stale_providers.push(clean);
                }
            };
            push_if_stale(&session.model.provider);
            for cp in &startup_connected {
                push_if_stale(&cp.provider_id);
            }
            if !stale_providers.is_empty() {
                trigger_providers_model_refresh_with_registry(
                    stale_providers,
                    &startup_reg,
                    session,
                    &mut state,
                    false,
                    &agent_tx,
                );
                state.discovery_is_background_auto = state.discovery_status.is_some();
            }
        }
    }

    // Warm the @file autocomplete cache off the UI thread so first '@' keystroke hits RAM.
    {
        let warm_tx = agent_tx.clone();
        mehh_coding_agent::file_complete::spawn_warm_file_paths_cache(session.cwd.clone(), move || {
            let _ = warm_tx.send(AgentSignal::FileCompletionWarmed);
        });
    }

    // Render initial screen BEFORE connecting MCP servers so frame 0 appears immediately.
    let mut render_error: Option<std::io::Error> = None;
    render_and_mark_approval(
        &mut state,
        &mut editor,
        &mut last_editor_theme_gen,
        session,
        &mut terminal,
        &mut renderer,
    )?;

    if connect_mcp_on_startup && mcp_manager.as_deref().is_none() {
        state.mcp_connecting = true;
        state.startup_mcp_generation = state.startup_mcp_generation.wrapping_add(1);
        state.startup_mcp_sandbox_snapshot = Some(session.sandbox_mcp_state_snapshot());
        state.startup_mcp_reload_requested = false;
        let startup_gen = state.startup_mcp_generation;
        let mcp_cwd = session.cwd.clone();
        let mcp_trusted = session.trusted;
        let mcp_sandbox = session.sandbox_config.clone();
        let tx_mcp = agent_tx.clone();
        let handle = tokio::spawn(async move {
            let res = McpManager::connect_from_configs_with_sandbox_state(
                &mcp_cwd,
                mcp_trusted,
                mcp_sandbox,
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx_mcp.send(AgentSignal::McpStartupConnected {
                generation: startup_gen,
                result: Box::new(res),
            });
        });
        startup_mcp_handle = Some(handle);
    }

    let mut cat_since = tokio::time::Instant::now();
    'outer: loop {
        sync_editor_theme(&mut editor, &state, &mut last_editor_theme_gen);
        enum LoopInput {
            Term(crossterm::event::Event),
            Signal(AgentSignal),
            Tick,
            CatFrame,
        }

        let input = if let Some(evt) = deferred_event.take() {
            LoopInput::Term(evt)
        } else {
            let Some(event_rx) = reader_guard.rx_mut() else {
                break 'outer;
            };
            let ticker_active = (!state.has_tool_approval()
                && (turn_running || background_busy || state.is_busy))
                || state.discovery_status.is_some()
                || state.mcp_connecting;
            let delay = crate::render::mehhcat::next_delay(&state, &editor)
                .filter(|_| matches!(terminal.size(), (52.., 17..)));
            tokio::select! {
                evt = event_rx.recv() => {
                    let Some(evt) = evt else { break 'outer; };
                    LoopInput::Term(evt)
                }
                Some(sig) = agent_rx.recv() => LoopInput::Signal(sig),
                _ = tick_interval.tick(), if ticker_active => LoopInput::Tick,
                _ = tokio::time::sleep_until(cat_since + delay.unwrap_or_default()), if state.terminal_focused && delay.is_some() => LoopInput::CatFrame,
            }
        };

        match input {
            LoopInput::Term(evt) => {
                if matches!(evt, Event::Key(_) | Event::Paste(_) | Event::Resize(_, _)) {
                    state.cat_frame = 0;
                    cat_since = tokio::time::Instant::now();
                }
                match evt {
                    Event::FocusGained => {
                        state.terminal_focused = true;
                        cat_since = tokio::time::Instant::now();
                    }
                    Event::FocusLost => state.terminal_focused = false,
                    Event::Resize(_new_cols, _new_rows) => {
                        for _ in 0..32 {
                            let next = match reader_guard.rx_mut() {
                                Some(rx) => rx.try_recv(),
                                None => break,
                            };
                            match next {
                                Ok(Event::Resize(_, _)) => {}
                                Ok(other) => {
                                    deferred_event = Some(other);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        renderer.reset();
                        if let Err(err) = render_and_mark_approval(
                            &mut state,
                            &mut editor,
                            &mut last_editor_theme_gen,
                            session,
                            &mut terminal,
                            &mut renderer,
                        ) {
                            render_error = Some(err);
                            break 'outer;
                        }
                    }
                    Event::Mouse(mouse) => {
                        let (drained_any, reconnected) = drain_signals_before_input(
                            &mut agent_rx,
                            session,
                            &mut state,
                            &agent_tx,
                            &mut mcp_manager,
                            &mut background_tasks,
                            &mut turn_running,
                            &mut background_busy,
                        )
                        .await;
                        let (restored_draft, warmed_ac) =
                            prepare_editor_input(&mut state, &mut editor, session, &agent_tx);
                        if state.has_tool_approval() && state.approval_first_rendered_at.is_none() {
                            if let Err(err) = render_and_mark_approval(
                                &mut state,
                                &mut editor,
                                &mut last_editor_theme_gen,
                                session,
                                &mut terminal,
                                &mut renderer,
                            ) {
                                render_error = Some(err);
                                break 'outer;
                            }
                            continue 'outer;
                        }
                        let had_modal = state.selector.is_some();
                        let (mut dirty, spawned) = handle_mouse_event_with_mcp(
                            mouse,
                            session,
                            &mut state,
                            &mut editor,
                            &mut wheel_accelerator,
                            &keybindings,
                            &agent_tx,
                            mcp_manager.as_deref_mut(),
                        )
                        .await;
                        if had_modal && state.selector.is_none() {
                            state.cat_frame = 0;
                            cat_since = tokio::time::Instant::now();
                        }
                        keybindings = state.keybindings.clone();
                        dirty |= drained_any || restored_draft || warmed_ac || reconnected;
                        if let Some(handle) = spawned {
                            background_tasks.push(handle);
                        }
                        dirty |= drain_pending_mcp_reconnect(
                            &mut state,
                            mcp_manager.as_deref_mut(),
                            session,
                            &agent_tx,
                            &mut background_tasks,
                        )
                        .await;
                        if matches!(
                            mouse.kind,
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                        ) {
                            for _ in 0..32 {
                                let next = match reader_guard.rx_mut() {
                                    Some(rx) => rx.try_recv(),
                                    None => break,
                                };
                                match next {
                                    Ok(Event::Mouse(m2))
                                        if matches!(
                                            m2.kind,
                                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                                        ) =>
                                    {
                                        let (d2, spawned2) = handle_mouse_event_with_mcp(
                                            m2,
                                            session,
                                            &mut state,
                                            &mut editor,
                                            &mut wheel_accelerator,
                                            &keybindings,
                                            &agent_tx,
                                            mcp_manager.as_deref_mut(),
                                        )
                                        .await;
                                        dirty |= d2;
                                        if let Some(handle) = spawned2 {
                                            background_tasks.push(handle);
                                        }
                                    }
                                    Ok(other) => {
                                        deferred_event = Some(other);
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                        if dirty {
                            if let Err(err) = render_and_mark_approval(
                                &mut state,
                                &mut editor,
                                &mut last_editor_theme_gen,
                                session,
                                &mut terminal,
                                &mut renderer,
                            ) {
                                render_error = Some(err);
                                break 'outer;
                            }
                        }
                    }
                    Event::Paste(pasted) => {
                        let (drained_any, reconnected) = drain_signals_before_input(
                            &mut agent_rx,
                            session,
                            &mut state,
                            &agent_tx,
                            &mut mcp_manager,
                            &mut background_tasks,
                            &mut turn_running,
                            &mut background_busy,
                        )
                        .await;
                        match process_paste_after_drain(
                            &pasted,
                            session,
                            &mut state,
                            &mut editor,
                            &agent_tx,
                            drained_any || reconnected,
                        ) {
                            PasteDispatch::RenderApprovalGuard => {
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            }
                            PasteDispatch::Redraw => {
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                            }
                            PasteDispatch::Noop => {}
                        }
                    }
                    Event::Key(key_event) => {
                        // Apply agent signals that are already queued so a key press
                        // cannot start a new turn before the previous one was persisted.
                        let (drained_any, reconnected) = drain_signals_before_input(
                            &mut agent_rx,
                            session,
                            &mut state,
                            &agent_tx,
                            &mut mcp_manager,
                            &mut background_tasks,
                            &mut turn_running,
                            &mut background_busy,
                        )
                        .await;
                        let (restored_draft, warmed_ac) =
                            prepare_editor_input(&mut state, &mut editor, session, &agent_tx);
                        // Zero-frame approval guard: if a new approval request arrived during signal
                        // drain (including back-to-back approvals), render it first and drop this keypress.
                        if state.has_tool_approval() && state.approval_first_rendered_at.is_none() {
                            if let Err(err) = render_and_mark_approval(
                                &mut state,
                                &mut editor,
                                &mut last_editor_theme_gen,
                                session,
                                &mut terminal,
                                &mut renderer,
                            ) {
                                render_error = Some(err);
                                break 'outer;
                            }
                            continue 'outer;
                        }
                        let Some(key_str) = normalize_crossterm_key(key_event) else {
                            if drained_any || restored_draft || reconnected || warmed_ac {
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                            }
                            continue 'outer;
                        };
                        {
                            // 1. Selector overlay handling
                            if state.selector.is_some() {
                                if state.selector.as_ref().map(|s| s.kind)
                                    == Some(SelectorKind::ToolApproval)
                                {
                                    handle_tool_approval_key(
                                        &key_str,
                                        &keybindings,
                                        session,
                                        &mut state,
                                    )
                                    .await;
                                    if let Err(err) = render_and_mark_approval(
                                        &mut state,
                                        &mut editor,
                                        &mut last_editor_theme_gen,
                                        session,
                                        &mut terminal,
                                        &mut renderer,
                                    ) {
                                        render_error = Some(err);
                                        break 'outer;
                                    }
                                    continue 'outer;
                                }

                                if state.selector.as_ref().map(|s| s.kind)
                                    == Some(SelectorKind::ConnectInput)
                                    && matches!(key_str.as_str(), "ctrl+v" | "alt+v")
                                {
                                    match mehh_coding_agent::clipboard::read_from_clipboard_async().await {
                                        Ok(content) => {
                                            let is_text = matches!(
                                                content,
                                                mehh_coding_agent::clipboard::ClipboardContent::Text(_)
                                            );
                                            let _ = input::apply_clipboard_content_with_tx(
                                                content,
                                                session,
                                                &mut state,
                                                &mut editor,
                                                Some(&agent_tx),
                                            );
                                            if !is_text {
                                                if let Some(ref mut inp) = state.connect_input {
                                                    inp.error = Some(
                                                        "Only text can be pasted here.".to_string(),
                                                    );
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            if let Some(ref mut inp) = state.connect_input {
                                                inp.error =
                                                    Some(format!("Clipboard read failed: {e}"));
                                            }
                                        }
                                    }
                                    if let Err(err) = render_and_mark_approval(
                                        &mut state,
                                        &mut editor,
                                        &mut last_editor_theme_gen,
                                        session,
                                        &mut terminal,
                                        &mut renderer,
                                    ) {
                                        render_error = Some(err);
                                        break 'outer;
                                    }
                                    continue 'outer;
                                }

                                if let Some(handle) = handle_non_approval_selector_key_with_mcp(
                                    &key_str,
                                    &keybindings,
                                    session,
                                    &mut state,
                                    &agent_tx,
                                    mcp_manager.as_deref_mut(),
                                )
                                .await
                                {
                                    background_tasks.push(handle);
                                }
                                keybindings = state.keybindings.clone();
                                drain_pending_mcp_reconnect(
                                    &mut state,
                                    mcp_manager.as_deref_mut(),
                                    session,
                                    &agent_tx,
                                    &mut background_tasks,
                                )
                                .await;
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            }

                            if state.inspector.tab.is_some() && !state.has_tool_approval() {
                                if keybindings.matches(&key_str, TuiAction::OpenJobs) {
                                    state.inspector.close();
                                    crate::jobs::open(&mut state, session);
                                } else if keybindings.matches(&key_str, TuiAction::OpenInspector) {
                                    state.inspector.close();
                                } else {
                                    state.inspector.handle_key(&key_str, &state.items);
                                }
                                if let Err(err) = render_and_mark_approval(
                                    &mut state, &mut editor, &mut last_editor_theme_gen,
                                    session, &mut terminal, &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            }
                            if matches!(key_str.as_str(), "ctrl+v" | "alt+v") {
                                match mehh_coding_agent::clipboard::read_from_clipboard_async().await {
                                    Ok(content) => {
                                        let _ = input::apply_clipboard_content_with_tx(
                                            content,
                                            session,
                                            &mut state,
                                            &mut editor,
                                            Some(&agent_tx),
                                        );
                                    }
                                    Err(e) => {
                                        state.push_item(TranscriptItem::System(format!(
                                            "Clipboard read failed: {e}"
                                        )));
                                    }
                                }
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            }

                            if editor.is_empty() && !state.pending_images.is_empty() {
                                if key_str == "backspace" {
                                    let _ = state.pending_images.pop();
                                    if let Err(err) = render_and_mark_approval(
                                        &mut state,
                                        &mut editor,
                                        &mut last_editor_theme_gen,
                                        session,
                                        &mut terminal,
                                        &mut renderer,
                                    ) {
                                        render_error = Some(err);
                                        break 'outer;
                                    }
                                    continue 'outer;
                                }
                                if key_str == "ctrl+u" {
                                    state.pending_images.clear();
                                    if let Err(err) = render_and_mark_approval(
                                        &mut state,
                                        &mut editor,
                                        &mut last_editor_theme_gen,
                                        session,
                                        &mut terminal,
                                        &mut renderer,
                                    ) {
                                        render_error = Some(err);
                                        break 'outer;
                                    }
                                    continue 'outer;
                                }
                            }

                            if dispatch_ui_toggle_hotkey(&key_str, &keybindings, &mut state, session) {
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            }
                            if keybindings.matches(&key_str, TuiAction::CycleModel) {
                                handle_cycle_model_hotkey(
                                    session,
                                    &mut state,
                                    turn_running || background_busy,
                                )
                                .await;
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            }

                            // 2. Interrupt handling depends on whether a turn or background operation is running
                            if turn_running || background_busy {
                                if keybindings.matches(&key_str, TuiAction::Interrupt) {
                                    let aborted = session.abort();
                                    let fg_aborted = state.fg_op_handle.take().is_some_and(|h| {
                                        let running = !h.is_finished();
                                        h.abort();
                                        running
                                    });
                                    let was_bg_busy = background_busy;
                                    if fg_aborted || was_bg_busy {
                                        state.active_fg_op_gen = state.active_fg_op_gen.wrapping_add(1);
                                        *mehh_ai::lock_recover(&session.active_cancel_slot()) = None;
                                        if std::mem::take(&mut state.fg_prep_had_mcp_refresh) {
                                            if let Some(mgr) = mcp_manager.as_deref_mut() {
                                                mgr.mark_tools_dirty();
                                            }
                                        }
                                        if fg_aborted {
                                            turn_running = false;
                                            background_busy = false;
                                            state.is_busy = false;
                                            state.status = None;
                                            *mehh_ai::lock_recover(&state.turn_completed_at) =
                                                Some(std::time::Instant::now());
                                        } else if !turn_running {
                                            background_busy = false;
                                            state.is_busy = false;
                                            state.status = None;
                                            *mehh_ai::lock_recover(&state.turn_completed_at) =
                                                Some(std::time::Instant::now());
                                        }
                                    }
                                    state.push_item(TranscriptItem::System(
                                        if aborted || fg_aborted || was_bg_busy {
                                            if fg_aborted || was_bg_busy {
                                                "Cancelled current operation.".to_string()
                                            } else {
                                                "Cancelling current turn...".to_string()
                                            }
                                        } else {
                                            "No running turn to cancel.".to_string()
                                        },
                                    ));
                                    if let Err(err) = render_and_mark_approval(
                                        &mut state,
                                        &mut editor,
                                        &mut last_editor_theme_gen,
                                        session,
                                        &mut terminal,
                                        &mut renderer,
                                    ) {
                                        render_error = Some(err);
                                        break 'outer;
                                    }
                                    continue 'outer;
                                }

                                if key_str == "alt+enter" {
                                    if editor.autocomplete.is_some() {
                                        editor.clear_autocomplete();
                                    }
                                    let text = editor.text();
                                    let trimmed = text.trim().to_string();
                                    if !trimmed.is_empty() || !state.pending_images.is_empty() {
                                        if turn_running {
                                            if queue_busy_submission(
                                                &trimmed,
                                                true,
                                                session,
                                                &mut state,
                                            )
                                            .await
                                            {
                                                if !is_sensitive_prompt_entry(&trimmed)
                                                    && editor.history.last().map(String::as_str)
                                                        != Some(trimmed.as_str())
                                                {
                                                    editor.history.push(trimmed.clone());
                                                }
                                                editor.clear();
                                                state.jobs.pasted = false;
                                            }
                                        } else {
                                            let _ = handle_busy_submit_or_notice(
                                                &trimmed,
                                                true,
                                                turn_running,
                                                background_busy,
                                                session,
                                                &mut state,
                                            )
                                            .await;
                                        }
                                    }
                                    if let Err(err) = render_and_mark_approval(
                                        &mut state,
                                        &mut editor,
                                        &mut last_editor_theme_gen,
                                        session,
                                        &mut terminal,
                                        &mut renderer,
                                    ) {
                                        render_error = Some(err);
                                        break 'outer;
                                    }
                                    continue 'outer;
                                }
                            } else if (keybindings.matches(&key_str, TuiAction::Interrupt)
                                || keybindings.matches(&key_str, TuiAction::ClearOrExit))
                                && ((state.discovery_status.is_some()
                                    && (!state.discovery_is_background_auto
                                        || (editor.is_empty() && editor.autocomplete.is_none())))
                                    || state.mcp_reconnect_handle.is_some()
                                    || state.mcp_connecting
                                    || startup_mcp_handle
                                        .as_ref()
                                        .is_some_and(|h| !h.is_finished())
                                    || background_tasks.has_pending())
                            {
                                session.abort();
                                if let Some(h) = state.fg_op_handle.take() {
                                    h.abort();
                                    state.active_fg_op_gen = state.active_fg_op_gen.wrapping_add(1);
                                }
                                if std::mem::take(&mut state.fg_prep_had_mcp_refresh) {
                                    if let Some(mgr) = mcp_manager.as_deref_mut() {
                                        mgr.mark_tools_dirty();
                                    }
                                }
                                state.cancel_active_discovery();
                                state.cancel_active_mcp_reconnect();
                                background_tasks.abort_all();
                                state.startup_mcp_generation =
                                    state.startup_mcp_generation.wrapping_add(1);
                                if let Some(h) = startup_mcp_handle.take() {
                                    h.abort();
                                }
                                if let Some((_gen, Ok(mgr))) = state.pending_startup_mcp.take() {
                                    tokio::spawn(async move {
                                        let _ = tokio::time::timeout(
                                            Duration::from_secs(3),
                                            mgr.close_all(),
                                        )
                                        .await;
                                    });
                                }
                                state.mcp_connecting = false;
                                state.startup_mcp_sandbox_snapshot = None;
                                state.startup_mcp_reload_requested = false;
                                state.pending_startup_prompt = None;
                                restore_deferred_retry_draft_images(&mut state);
                                background_busy = false;
                                state.is_busy = false;
                                state.status = None;
                                state.discovery_status = None;
                                state.push_item(TranscriptItem::System(
                                    "Cancelled background operation.".to_string(),
                                ));
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            } else if keybindings.matches(&key_str, TuiAction::ClearOrExit)
                                && editor.is_empty()
                                && !editor.in_history_search()
                            {
                                break 'outer;
                            }

                            // Scroll keybindings operate regardless of turn state when selector is closed
                            if should_handle_transcript_scroll(&editor, &key_str)
                                && keybindings.matches(&key_str, TuiAction::ScrollUp)
                            {
                                let max_scroll = state.last_max_scroll.load(Ordering::Relaxed);
                                scroll_up_anchored(&mut state, 5, max_scroll);
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            }
                            if should_handle_transcript_scroll(&editor, &key_str)
                                && keybindings.matches(&key_str, TuiAction::ScrollDown)
                            {
                                let max_scroll = state.last_max_scroll.load(Ordering::Relaxed);
                                scroll_down_anchored(&mut state, 5, max_scroll);
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            }
                            if keybindings.matches(&key_str, TuiAction::ScrollBottom) {
                                reset_scroll_to_bottom(&mut state);
                                if let Err(err) = render_and_mark_approval(
                                    &mut state,
                                    &mut editor,
                                    &mut last_editor_theme_gen,
                                    session,
                                    &mut terminal,
                                    &mut renderer,
                                ) {
                                    render_error = Some(err);
                                    break 'outer;
                                }
                                continue 'outer;
                            }

                            // 3. Normal editor input handling
                            let before_cursor = (
                                editor.cursor_row,
                                editor.cursor_col,
                                editor
                                    .autocomplete
                                    .as_ref()
                                    .map(|a| (a.selected, a.items.len())),
                            );
                            let had_approval = state.has_tool_approval();
                            let output = editor.handle_editor_key_action(&key_str, &keybindings);
                            match output {
                                EditorKeyAction::Submit(submitted) => {
                                    scrub_sensitive_submission(&mut editor);
                                    let trimmed = submitted.trim();
                                    if trimmed.is_empty() && state.pending_images.is_empty() {
                                        sync_jobs_pasted(&mut state, &editor);
                                        if let Err(err) = render_and_mark_approval(
                                            &mut state,
                                            &mut editor,
                                            &mut last_editor_theme_gen,
                                            session,
                                            &mut terminal,
                                            &mut renderer,
                                        ) {
                                            render_error = Some(err);
                                            break 'outer;
                                        }
                                        continue 'outer;
                                    }

                                    match handle_busy_submit_or_notice(
                                        trimmed,
                                        false,
                                        turn_running,
                                        background_busy,
                                        session,
                                        &mut state,
                                    )
                                    .await
                                    {
                                        BusySubmitOutcome::Queued | BusySubmitOutcome::Local => {
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                            continue 'outer;
                                        }
                                        BusySubmitOutcome::Rejected => {
                                            editor.set_text(&submitted);
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                            continue 'outer;
                                        }
                                        BusySubmitOutcome::NotBusy => {}
                                    }

                                    let slash_outcome = if trimmed.is_empty() {
                                        SlashCommandOutcome::NotACommand
                                    } else {
                                        handle_slash_command(
                                            trimmed,
                                            session,
                                            &mut state,
                                            mcp_manager.as_deref_mut(),
                                        )
                                        .await
                                    };
                                    state.jobs.pasted = false;
                                    match slash_outcome {
                                        SlashCommandOutcome::Quit => {
                                            break 'outer;
                                        }
                                        SlashCommandOutcome::Handled => {
                                            keybindings = state.keybindings.clone();
                                            if let Some(refresh_target) =
                                                state.pending_model_refresh.take()
                                            {
                                                let open_picker = std::mem::take(
                                                    &mut state.pending_open_model_picker,
                                                );
                                                trigger_model_refresh(
                                                    &refresh_target,
                                                    session,
                                                    &mut state,
                                                    open_picker,
                                                    &agent_tx,
                                                )
                                                .await;
                                            }
                                            drain_pending_mcp_reconnect(
                                                &mut state,
                                                mcp_manager.as_deref_mut(),
                                                session,
                                                &agent_tx,
                                                &mut background_tasks,
                                            )
                                            .await;
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                        }
                                        SlashCommandOutcome::StartOAuthLogin(provider) => {
                                            let auth_file = state.auth_file.clone();
                                            background_tasks.push(spawn_oauth_login(
                                                &provider,
                                                auth_file,
                                                &mut state,
                                                &agent_tx,
                                            ));
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                        }
                                        SlashCommandOutcome::StartMcpReconnect(target) => {
                                            if state.mcp_reconnect_fail_closed
                                                || state.pending_mcp_reconnect.is_some()
                                            {
                                                state.queue_mcp_reconnect(
                                                    super::state::PendingMcpReconnect::FullReload,
                                                );
                                                drain_pending_mcp_reconnect(
                                                    &mut state,
                                                    mcp_manager.as_deref_mut(),
                                                    session,
                                                    &agent_tx,
                                                    &mut background_tasks,
                                                )
                                                .await;
                                            } else if let Some(handle) = spawn_mcp_reconnect(
                                                target.as_deref(),
                                                mcp_manager.as_deref(),
                                                &mut state,
                                                &agent_tx,
                                            ) {
                                                background_tasks.push(handle);
                                            }
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                        }
                                        SlashCommandOutcome::StartMcpResources => {
                                            if let Some(handle) = spawn_mcp_resources(
                                                mcp_manager.as_deref(),
                                                &mut state,
                                                &agent_tx,
                                            ) {
                                                background_tasks.push(handle);
                                            }
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                        }
                                        SlashCommandOutcome::Compact(custom_instructions) => {
                                            let keep = mehh_coding_agent::compaction::CompactionSettings::for_context_window(
                                                session.active_context_window(),
                                                true,
                                            )
                                            .keep_recent_tokens;
                                            let active_entries =
                                                session.session().active_path_entries();
                                            if let Some(prep) =
                                                mehh_coding_agent::compaction::prepare_compaction_refs(
                                                    &active_entries,
                                                    keep,
                                                )
                                            {
                                                if let Some(old) = state.fg_op_handle.take() {
                                                    old.abort();
                                                }
                                                state.active_fg_op_gen =
                                                    state.active_fg_op_gen.wrapping_add(1);
                                                state.begin_busy_operation(
                                                    "Compacting session history...",
                                                );
                                                state.fg_op_handle = Some(start_manual_compaction(
                                                    session,
                                                    state.active_fg_op_gen,
                                                    prep,
                                                    custom_instructions,
                                                    state.auth_file.as_deref(),
                                                    &agent_tx,
                                                ));
                                                background_busy = true;
                                            } else {
                                                state.invalidate_context_tokens();
                                                state.push_item(TranscriptItem::System(
                                                    "History below compaction threshold; no compaction performed.".to_string(),
                                                ));
                                            }
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                        }
                                        SlashCommandOutcome::StartTreeNavigate { entry_id } => {
                                            match session.prepare_tree_navigation_summary(&entry_id) {
                                                Err(e) => state.push_item(TranscriptItem::System(format!(
                                                    "Failed to switch branch: {e}"
                                                ))),
                                                Ok(None) => {
                                                    match session.apply_tree_navigation_async(&entry_id, None, None).await {
                                                        Ok(()) => {
                                                            super::commands::finish_interactive_session_switch(session, &mut state).await;
                                                            super::state::sync_state_from_session(&mut state, session);
                                                            state.push_item(TranscriptItem::System(format!(
                                                                "Switched to branch at {entry_id}"
                                                            )));
                                                        }
                                                        Err(e) => state.push_item(TranscriptItem::System(format!(
                                                            "Failed to switch branch: {e}"
                                                        ))),
                                                    }
                                                }
                                                Ok(Some((old_leaf_id, entries))) => {
                                                    if let Some(old) = state.fg_op_handle.take() {
                                                        old.abort();
                                                    }
                                                    state.active_fg_op_gen =
                                                        state.active_fg_op_gen.wrapping_add(1);
                                                    state.begin_busy_operation(
                                                        "Summarizing abandoned branch...",
                                                    );
                                                    state.fg_op_handle = Some(start_tree_navigation(
                                                        session,
                                                        state.active_fg_op_gen,
                                                        entry_id,
                                                        old_leaf_id,
                                                        entries,
                                                        state.auth_file.as_deref(),
                                                        &agent_tx,
                                                    ));
                                                    background_busy = true;
                                                }
                                            }
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                        }
                                        SlashCommandOutcome::RetryLastPrompt => {
                                            match prepare_retry_submission(&state) {
                                                Ok((retry_trimmed, retry_submitted, retry_expand)) => {
                                                    let replay_images = retry_images(&state);
                                                    let prev_draft = std::mem::replace(
                                                        &mut state.pending_images,
                                                        replay_images,
                                                    );
                                                    let launched = match dispatch_foreground_prompt(
                                                        retry_trimmed,
                                                        retry_submitted,
                                                        retry_expand,
                                                        session,
                                                        &mut state,
                                                        &mut editor,
                                                        &mut last_editor_theme_gen,
                                                        mcp_manager.as_deref_mut(),
                                                        &agent_tx,
                                                        &mut turn_running,
                                                        &mut terminal,
                                                        &mut renderer,
                                                    )
                                                    .await
                                                    {
                                                        Ok(v) => v,
                                                        Err(err) => {
                                                            render_error = Some(err);
                                                            break 'outer;
                                                        }
                                                    };
                                                    if launched
                                                        || state.pending_startup_prompt.is_none()
                                                    {
                                                        state.pending_images = prev_draft;
                                                    } else {
                                                        state.deferred_retry_draft_images =
                                                            Some(prev_draft);
                                                        continue 'outer;
                                                    }
                                                }
                                                Err(msg) => {
                                                    state.push_item(TranscriptItem::System(
                                                        msg.to_string(),
                                                    ));
                                                }
                                            }
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                        }
                                        SlashCommandOutcome::NotACommand => {
                                            let history_entry = trimmed.to_string();
                                            let ((effective_trimmed, effective_submitted), expand_input) =
                                                match classify_non_builtin_slash_submission(
                                                    trimmed, session,
                                                ) {
                                                    NonBuiltinSlashAction::PassThrough => {
                                                        ((trimmed.to_string(), submitted), true)
                                                    }
                                                    NonBuiltinSlashAction::SendLiteral(literal) => {
                                                        ((literal.clone(), literal), false)
                                                    }
                                                    NonBuiltinSlashAction::RejectUnknownCommand {
                                                        cmd,
                                                        suggestion,
                                                    } => {
                                                        editor.set_text(&submitted);
                                                        let hint = suggestion
                                                            .map(|s| format!(" Did you mean '{s}'?"))
                                                            .unwrap_or_default();
                                                        state.push_item(TranscriptItem::System(
                                                            format!(
                                                                "Unknown command '{cmd}'.{hint} (Prefix with // to send literally)"
                                                            ),
                                                        ));
                                                        if let Err(err) = render_and_mark_approval(
                                                            &mut state,
                                                            &mut editor,
                                                            &mut last_editor_theme_gen,
                                                            session,
                                                            &mut terminal,
                                                            &mut renderer,
                                                        ) {
                                                            render_error = Some(err);
                                                            break 'outer;
                                                        }
                                                        continue 'outer;
                                                    }
                                                };
                                            if !session.no_session() {
                                                append_prompt_history_background(history_entry);
                                            }
                                            let launched = match dispatch_foreground_prompt(
                                                effective_trimmed,
                                                effective_submitted,
                                                expand_input,
                                                session,
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                mcp_manager.as_deref_mut(),
                                                &agent_tx,
                                                &mut turn_running,
                                                &mut terminal,
                                                &mut renderer,
                                            )
                                            .await
                                            {
                                                Ok(v) => v,
                                                Err(err) => {
                                                    render_error = Some(err);
                                                    break 'outer;
                                                }
                                            };
                                            if !launched {
                                                continue 'outer;
                                            }
                                            if let Err(err) = render_and_mark_approval(
                                                &mut state,
                                                &mut editor,
                                                &mut last_editor_theme_gen,
                                                session,
                                                &mut terminal,
                                                &mut renderer,
                                            ) {
                                                render_error = Some(err);
                                                break 'outer;
                                            }
                                        }
                                    }
                                }
                                EditorKeyAction::Changed => {
                                    sync_jobs_pasted(&mut state, &editor);
                                    update_autocomplete_for_state(
                                        &mut editor,
                                        session,
                                        &mut state,
                                        Some(&agent_tx),
                                    );
                                    if let Err(err) = render_and_mark_approval(
                                        &mut state,
                                        &mut editor,
                                        &mut last_editor_theme_gen,
                                        session,
                                        &mut terminal,
                                        &mut renderer,
                                    ) {
                                        render_error = Some(err);
                                        break 'outer;
                                    }
                                }
                                EditorKeyAction::Unhandled | EditorKeyAction::Handled => {
                                    sync_autocomplete_on_editor_none_with_tx(
                                        &mut editor,
                                        &key_str,
                                        session,
                                        &mut state,
                                        Some(&agent_tx),
                                    );
                                    let after_cursor = (
                                        editor.cursor_row,
                                        editor.cursor_col,
                                        editor
                                            .autocomplete
                                            .as_ref()
                                            .map(|a| (a.selected, a.items.len())),
                                    );
                                    if drained_any
                                        || restored_draft
                                        || reconnected
                                        || warmed_ac
                                        || after_cursor != before_cursor
                                        || state.has_tool_approval() != had_approval
                                    {
                                        if let Err(err) = render_and_mark_approval(
                                            &mut state,
                                            &mut editor,
                                            &mut last_editor_theme_gen,
                                            session,
                                            &mut terminal,
                                            &mut renderer,
                                        ) {
                                            render_error = Some(err);
                                            break 'outer;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            LoopInput::Signal(first_sig) => {
                let mut should_render = false;
                let mut first_opt = Some(first_sig);
                for idx in 0..64 {
                    let sig = if idx == 0 {
                        match first_opt.take() {
                            Some(s) => s,
                            None => break,
                        }
                    } else {
                        match agent_rx.try_recv() {
                            Ok(s) => s,
                            Err(_) => break,
                        }
                    };
                    let mut sig = match handle_mcp_reconnect_signal(
                        sig,
                        mcp_manager.as_deref_mut(),
                        session,
                        &mut state,
                        &agent_tx,
                        &mut turn_running,
                    )
                    .await
                    {
                        Ok(()) => {
                            should_render = true;
                            continue;
                        }
                        Err(sig) => sig,
                    };
                    if let AgentSignal::McpStartupConnected { generation, result } = sig {
                        startup_mcp_handle = None;
                        mcp_manager.apply_startup_result(
                            (generation, *result),
                            session,
                            &mut state,
                            &agent_tx,
                            &mut turn_running,
                        )
                        .await;
                        should_render = true;
                    } else if matches!(sig, AgentSignal::FileCompletionWarmed) {
                        if state.selector.is_none() && !state.has_tool_approval() {
                            update_autocomplete_for_state(
                                &mut editor,
                                session,
                                &mut state,
                                Some(&agent_tx),
                            );
                            should_render = true;
                        }
                    } else if let AgentSignal::AutocompleteCacheWarmed(res) = sig {
                        if apply_autocomplete_warm_result(*res, session, &mut state)
                            && state.selector.is_none()
                            && !state.has_tool_approval()
                        {
                            update_autocomplete_for_state(
                                &mut editor,
                                session,
                                &mut state,
                                Some(&agent_tx),
                            );
                            should_render = true;
                        }
                    } else {
                        let is_prep_signal = matches!(
                            sig,
                            AgentSignal::ReadyForTurn(_)
                                | AgentSignal::PrepFailed { .. }
                                | AgentSignal::PrepAborted { .. }
                        );
                        if is_prep_signal {
                            preprocess_prep_signal(
                                &mut sig,
                                mcp_manager.as_deref_mut(),
                                session,
                                &mut state,
                            );
                        }
                        let render_immediately = matches!(
                            sig,
                            AgentSignal::ToolApprovalRequest(_)
                                | AgentSignal::SystemMessage(_)
                                | AgentSignal::LoginCompleted { .. }
                                | AgentSignal::ModelsDiscovered { .. }
                                | AgentSignal::PrepFailed { .. }
                                | AgentSignal::PrepAborted { .. }
                        );
                        let outcome =
                            handle_agent_signal_async(sig, session, &mut state, &agent_tx).await;
                        let is_end = matches!(
                            outcome,
                            SignalOutcome::TurnEnded | SignalOutcome::BackgroundEnded
                        );
                        let changed = apply_signal_outcome(outcome, &mut state, &mut turn_running);
                        if is_end {
                            background_busy = false;
                        }
                        if changed || render_immediately {
                            should_render = true;
                        }
                    }
                }
                if state.pending_mcp_reconnect.is_some() {
                    should_render |= drain_pending_mcp_reconnect(
                        &mut state,
                        mcp_manager.as_deref_mut(),
                        session,
                        &agent_tx,
                        &mut background_tasks,
                    )
                    .await;
                }
                should_render |= maybe_launch_pending_startup_prompt(
                    session,
                    &mut state,
                    &agent_tx,
                    &mut turn_running,
                )
                .await;
                if should_render {
                    if let Err(err) = render_and_mark_approval(
                        &mut state,
                        &mut editor,
                        &mut last_editor_theme_gen,
                        session,
                        &mut terminal,
                        &mut renderer,
                    ) {
                        render_error = Some(err);
                        break 'outer;
                    }
                }
                // Streaming updates are painted by the 80 ms tick, so a burst of
                // token deltas does not rebuild the frame for every delta.
            }
            LoopInput::Tick | LoopInput::CatFrame => {
                if matches!(input, LoopInput::CatFrame) {
                    state.cat_frame += 1;
                    cat_since = tokio::time::Instant::now();
                } else {
                    state.loader.tick();
                }
                if let Err(err) = render_and_mark_approval(
                    &mut state,
                    &mut editor,
                    &mut last_editor_theme_gen,
                    session,
                    &mut terminal,
                    &mut renderer,
                ) {
                    render_error = Some(err);
                    break 'outer;
                }
            }
        }
    }

    session.abort();
    session.set_approval_handler(None);
    state.cancel_active_discovery();
    state.cancel_active_mcp_reconnect();
    state.abort_turn_tasks();
    background_tasks.abort_all();
    if let Some(mut handle) = startup_mcp_handle.take() {
        if tokio::time::timeout(Duration::from_millis(500), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
        }
    }
    if let Some((_gen, Ok(mgr))) = state.pending_startup_mcp.take() {
        let _ = tokio::time::timeout(Duration::from_secs(3), mgr.close_all()).await;
    }
    while let Ok(sig) = agent_rx.try_recv() {
        if let AgentSignal::McpStartupConnected { result, .. } = sig {
            if let Ok(mgr) = *result {
                let _ = tokio::time::timeout(Duration::from_secs(3), mgr.close_all()).await;
            }
        }
    }
    if tokio::time::timeout(Duration::from_secs(3), session.shell_jobs().shutdown())
        .await
        .is_err()
    {
        session.shell_jobs().cancel_all();
    }
    if let Some(pending) = state.pending_approval.take() {
        let _ = pending.reply_tx.send(false);
    }
    state.approval_first_rendered_at = None;
    drop(reader_guard);
    if let Some(err) = render_error {
        return Err(err.into());
    }
    Ok(())
}

async fn drain_pending_mcp_reconnect(
    state: &mut InteractiveState,
    mcp_manager: Option<&mut McpManager>,
    session: &mut AgentSession,
    agent_tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    background_tasks: &mut TaskAbortGuard,
) -> bool {
    if let Some(kind) = state.pending_mcp_reconnect.take() {
        let items_before = state.items.len();
        if let Some(handle) = spawn_pending_mcp_reconnect(
            kind,
            mcp_manager,
            session,
            state,
            agent_tx,
        )
        .await
        {
            background_tasks.push(handle);
            return true;
        }
        return state.items.len() != items_before;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dispatch_foreground_prompt_defers_while_mcp_reconnect_handle_is_active() {
        let dir = crate::TempTestDir::new("dispatch_defer_mcp_reconnect");
        let mut session = mehh_coding_agent::AgentSession::new_with_trust(
            dir.path().to_path_buf(),
            mehh_ai::faux_model(),
            Arc::new(mehh_ai::FauxProvider::new()),
            mehh_coding_agent::SessionManager::in_memory(dir.path()),
            mehh_coding_agent::Settings::default(),
            true,
        );
        let mut state = InteractiveState::new(Vec::new(), &session.settings);
        state.mcp_connecting = false;
        state.pending_mcp_reconnect = None;
        let active_reconnect = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        })
        .abort_handle();
        state.mcp_reconnect_handle = Some(active_reconnect);

        let mut editor = Editor::new();
        let mut last_gen = 0u64;
        let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut turn_running = false;
        let mut term = mehh_tui::MockTerminal::new(80, 24);
        let mut renderer = TuiRenderer::new();

        let launched = dispatch_foreground_prompt(
            "hello".to_string(),
            "hello".to_string(),
            true,
            &mut session,
            &mut state,
            &mut editor,
            &mut last_gen,
            None,
            &agent_tx,
            &mut turn_running,
            &mut term,
            &mut renderer,
        )
        .await
        .unwrap();

        assert!(
            !launched && !turn_running,
            "prompt submitted while mcp_reconnect_handle is active must defer instead of launching immediately"
        );
        assert_eq!(
            state.pending_startup_prompt,
            Some(("hello".to_string(), "hello".to_string(), true))
        );
        state.cancel_active_mcp_reconnect();
    }

    #[tokio::test]
    async fn dispatch_foreground_prompt_deferral_preserves_expand_input_false() {
        let dir = crate::TempTestDir::new("dispatch_defer_expand_false");
        let mut session = mehh_coding_agent::AgentSession::new_with_trust(
            dir.path().to_path_buf(),
            mehh_ai::faux_model(),
            Arc::new(mehh_ai::FauxProvider::new()),
            mehh_coding_agent::SessionManager::in_memory(dir.path()),
            mehh_coding_agent::Settings::default(),
            true,
        );
        let mut state = InteractiveState::new(Vec::new(), &session.settings);
        let active_reconnect = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        })
        .abort_handle();
        state.mcp_reconnect_handle = Some(active_reconnect);

        let mut editor = Editor::new();
        let mut last_gen = 0u64;
        let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut turn_running = false;
        let mut term = mehh_tui::MockTerminal::new(80, 24);
        let mut renderer = TuiRenderer::new();

        let launched = dispatch_foreground_prompt(
            "/skill:manual-only".to_string(),
            "/skill:manual-only".to_string(),
            false,
            &mut session,
            &mut state,
            &mut editor,
            &mut last_gen,
            None,
            &agent_tx,
            &mut turn_running,
            &mut term,
            &mut renderer,
        )
        .await
        .unwrap();

        assert!(
            !launched && !turn_running,
            "literal prompt submitted while MCP reconnect is pending must defer"
        );
        assert_eq!(
            state.pending_startup_prompt,
            Some((
                "/skill:manual-only".to_string(),
                "/skill:manual-only".to_string(),
                false
            )),
            "deferral must preserve expand_input=false so replay stays literal"
        );
        state.cancel_active_mcp_reconnect();
    }

    #[test]
    fn restore_deferred_retry_draft_images_prepends_ahead_of_new_paste_and_caps() {
        let mut state = InteractiveState::new(Vec::new(), &mehh_coding_agent::Settings::default());
        let draft_png = b"\x89PNG\r\n\x1a\ndraft".to_vec();
        let pasted_png = b"\x89PNG\r\n\x1a\npasted".to_vec();
        state.deferred_retry_draft_images = Some(vec![mehh_ai::ImageContent {
            data: mehh_coding_agent::clipboard::base64_encode(&draft_png),
            mime_type: "image/png".to_string(),
        }]);
        state.push_pasted_png(pasted_png.clone()).unwrap();

        restore_deferred_retry_draft_images(&mut state);
        assert!(state.deferred_retry_draft_images.is_none());
        assert_eq!(
            state.pending_images.len(),
            2,
            "pasting a new image while /retry is deferred must not be overwritten"
        );
        assert_eq!(
            mehh_coding_agent::clipboard::base64_decode(&state.pending_images[0].data).unwrap(),
            draft_png
        );
        assert_eq!(
            mehh_coding_agent::clipboard::base64_decode(&state.pending_images[1].data).unwrap(),
            pasted_png
        );

        // Restoring past the 32 MiB cap drops overflow and records a warning.
        state.pending_images.clear();
        let huge_len = ((32 * 1024 * 1024usize) / 3) * 4 + 16;
        state.deferred_retry_draft_images = Some(vec![mehh_ai::ImageContent {
            data: "A".repeat(huge_len),
            mime_type: "image/png".to_string(),
        }]);
        state.push_pasted_png(pasted_png).unwrap();
        restore_deferred_retry_draft_images(&mut state);
        assert_eq!(state.pending_images.len(), 1);
        assert!(state.items.iter().any(|it| matches!(
            it,
            TranscriptItem::System(s) if s.contains("32 MiB limit")
        )));
    }

    #[tokio::test]
    async fn drain_signals_before_input_does_not_clobber_turn_running_on_turn_ended_plus_mcp_startup() {
        let dir = crate::TempTestDir::new("drain_turn_ended_mcp_startup");
        let mut session = mehh_coding_agent::AgentSession::new_with_trust(
            dir.path().to_path_buf(),
            mehh_ai::faux_model(),
            Arc::new(mehh_ai::FauxProvider::new()),
            mehh_coding_agent::SessionManager::in_memory(dir.path()),
            mehh_coding_agent::Settings::default(),
            true,
        );
        let mut state = InteractiveState::new(Vec::new(), &session.settings);
        state.startup_mcp_generation = 1;
        state.mcp_connecting = true;
        state.pending_startup_prompt = Some(("next".to_string(), "next".to_string(), true));

        let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel();
        agent_tx
            .send(AgentSignal::Finished(Default::default(), vec![mehh_ai::Message::Assistant(
                mehh_ai::faux_assistant_message("done"),
            )]))
            .unwrap();
        agent_tx
            .send(AgentSignal::McpStartupConnected {
                generation: 1,
                result: Box::new(Err("no servers".to_string())),
            })
            .unwrap();

        let mut mcp_opt: Option<mehh_coding_agent::mcp_manager::McpManager> = None;
        let mut mcp_slot = McpManagerSlot(&mut mcp_opt);
        let mut bg_tasks = TaskAbortGuard::new();
        let mut turn_running = true;
        let mut background_busy = false;

        let _ = drain_signals_before_input(
            &mut agent_rx,
            &mut session,
            &mut state,
            &agent_tx,
            &mut mcp_slot,
            &mut bg_tasks,
            &mut turn_running,
            &mut background_busy,
        )
        .await;

        assert!(
            turn_running,
            "TurnEnded followed by McpStartupConnected launching pending_startup_prompt must keep turn_running = true"
        );
        state.abort_turn_tasks();

        // Also ensure McpReconnected arriving while a foreground turn is already active
        // does not falsely see running=false and launch pending_startup_prompt mid-turn.
        state.mcp_reconnect_generation = 3;
        state.mcp_reconnect_handle = Some(tokio::spawn(async {}).abort_handle());
        state.pending_startup_prompt = Some(("queued".to_string(), "queued".to_string(), true));
        agent_tx
            .send(AgentSignal::McpReconnected {
                generation: 3,
                outcomes: Vec::new(),
            })
            .unwrap();
        turn_running = true;
        let _ = drain_signals_before_input(
            &mut agent_rx,
            &mut session,
            &mut state,
            &agent_tx,
            &mut mcp_slot,
            &mut bg_tasks,
            &mut turn_running,
            &mut background_busy,
        )
        .await;
        assert!(
            state.pending_startup_prompt.is_some(),
            "McpReconnected while turn_running is already true must leave pending_startup_prompt deferred"
        );
    }
}

