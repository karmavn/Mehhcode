use super::*;

pub(crate) const MAX_OVERFLOW_RETRIES: u8 = 3;
pub(crate) const RAIL_LAYOUT_BIT: usize = 1 << 3;

#[derive(Debug, Clone, PartialEq)]
pub struct SubagentToolRow {
    pub call_id: String,
    pub summary: String,
    pub status: String,
}

/// One child row inside a nested subagent group, keyed by `child_id`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubagentChildRow {
    pub child_id: String,
    pub label: String,
    pub status: String,
    pub detail: String,
    pub task: String,
    /// Recent calls in this session, newest first. Never stores raw tool arguments.
    pub tools: std::collections::VecDeque<SubagentToolRow>,
}

/// Transcript display entry in the interactive session.
#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptItem {
    User(String),
    Assistant {
        thinking: String,
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        status: String,
        is_error: bool,
        args_summary: String,
        output_preview: Vec<String>,
        diff: Option<String>,
        duration_ms: Option<u64>,
    },
    /// Nested subagent tool call with its per-child progress rows.
    Subagent {
        id: String,
        mode: String,
        status: String,
        is_error: bool,
        children: Vec<SubagentChildRow>,
    },
    System(String),
}

/// The kind of picker overlay currently open above the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectorKind {
    Jobs,
    Model,
    Mode,
    Thinking,
    Theme,
    Tree,
    Resume,
    Settings,
    Login,
    ConnectMethod,
    ConnectInput,
    ToolApproval,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectInputKind {
    ApiKey {
        provider: String,
        display_name: String,
    },
    CustomProviderId,
    CustomBaseUrl {
        provider_id: String,
    },
    CustomApiKey {
        provider_id: String,
        base_url: String,
    },
}

#[derive(Debug, Clone)]
pub struct ConnectInputState {
    pub kind: ConnectInputKind,
    pub value: String,
    pub masked: bool,
    pub error: Option<String>,
}

pub(crate) type CachedResumeItems =
    Option<(std::time::Instant, (PathBuf, Option<PathBuf>), Vec<mehh_tui::SelectItem>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickAction {
    OpenModelPicker,
    OpenConnectProvider,
    CycleThinking,
    OpenModePicker,
    OpenSandboxStatus,
    OpenSessionSwitcher,
    NewSession,
    OpenSettings,
    OpenHelp,
    OpenJobs,
    JobDetail(String),
    AgentDetail(String),
    Inspect(InspectorTab, Option<usize>),
    CloseInspector,
    ScrollToBottom,
    SelectModalRow(usize),
    ClickSettingsRow {
        filtered_idx: usize,
        setting_id: String,
    },
    ApproveToolChoice(String),
    SelectAutocompleteRow(usize),
    CloseModal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickRegion {
    pub row: usize,
    pub col_start: usize,
    pub col_end: usize,
    pub action: ClickAction,
}

/// A picker overlay: the list of choices plus the context needed to apply one.
#[derive(Debug, Clone)]
pub struct Selector {
    pub kind: SelectorKind,
    pub list: SelectList,
    pub settings_list: Option<SettingsList>,
}

#[derive(Clone)]
pub(super) struct StreamingMarkdownPrefix {
    pub(super) prefix_byte_len: usize,
    pub(super) prefix_hasher: super::render::IncrementalHasher128,
    pub(super) prefix_lines: Arc<[String]>,
    pub(super) ends_with_html_block: bool,
    pub(super) width: usize,
    pub(super) theme_name_hash: u64,
    pub(super) theme_generation: u64,
}

pub(crate) const MAX_POST_COMPACTION_ITEMS: usize = 200;

pub(super) struct CachedTranscriptEntry {
    pub(super) static_layout: bool,
    pub(super) width: usize,
    pub(super) flags: u8,
    pub(super) frame: usize,
    pub(super) thinking_elapsed: u64,
    pub(super) theme_name_hash: u64,
    pub(super) theme_generation: u64,
    pub(super) item_rev: Option<u64>,
    pub(super) item_hash: Option<[u8; 16]>,
    pub(super) thinking_hash: [u8; 16],
    pub(super) thinking_lines: Arc<[String]>,
    pub(super) text_hash: Option<[u8; 16]>,
    pub(super) text_prefix_lines: Arc<[String]>,
    pub(super) text_needs_sep: bool,
    pub(super) text_tail_lines: Arc<[String]>,
    pub(super) streaming_md: Option<StreamingMarkdownPrefix>,
    pub(super) lines: Arc<[String]>,
}

pub(super) struct CachedContextTokens {
    pub(super) overhead_tokens: u64,
    pub(super) entry_count: usize,
    pub(super) leaf_id: Option<String>,
    pub(super) total: u64,
}

pub(super) type TranscriptCache = Vec<Option<CachedTranscriptEntry>>;

/// Extracts only `[start..end]` lines from cached transcript segments so off-screen
/// turns never allocate or clone strings during an 80ms frame tick.
pub(super) fn slice_transcript_segments(
    segments: &[Arc<[String]>],
    total: usize,
    start: usize,
    end: usize,
) -> Vec<String> {
    if start >= end {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(end - start);
    let mut cursor = 0usize;
    // Most frames show the tail. Locate the first visible segment from
    // the nearer end, preserving the order of lines within each segment.
    let mut segments = segments;
    if start > total.saturating_sub(end) {
        cursor = total;
        let mut first = segments.len();
        while first > 0 && cursor > start {
            first -= 1;
            cursor -= segments[first].len();
        }
        segments = &segments[first..];
    }
    for seg in segments {
        let seg_end = cursor + seg.len();
        if seg_end > start && cursor < end {
            let lo = start.saturating_sub(cursor);
            let hi = end.min(seg_end) - cursor;
            out.extend(seg[lo..hi].iter().cloned());
        }
        cursor = seg_end;
        if cursor >= end {
            break;
        }
    }
    out
}

pub(super) fn anchored_scroll_offset(anchor: usize, growth: usize, offset: usize) -> usize {
    if offset == 0 {
        0
    } else {
        anchor.saturating_add(growth)
    }
}

fn apply_anchored_scroll(state: &mut InteractiveState, anchor: usize, next_total: usize) {
    if next_total == 0 {
        state.scroll_offset = 0;
        state.scroll_anchor.store(0, Ordering::Relaxed);
    } else {
        // Transfer scroll budget from `scroll_anchor` while keeping
        // `scroll_offset >= 1` so `render_interactive_frame` preserves the anchor.
        let new_anchor = anchor.min(next_total.saturating_sub(1));
        state.scroll_anchor.store(new_anchor, Ordering::Relaxed);
        state.scroll_offset = next_total - new_anchor;
    }
}

/// Scrolls up while staying consistent with the combined `scroll_offset + scroll_anchor` distance.
pub(super) fn scroll_up_anchored(state: &mut InteractiveState, lines: usize, max_scroll: usize) {
    let anchor = state.scroll_anchor.load(Ordering::Relaxed);
    let next_total = state
        .scroll_offset
        .saturating_add(anchor)
        .saturating_add(lines)
        .min(max_scroll);
    apply_anchored_scroll(state, anchor, next_total);
}

/// Scrolls down smoothly without resetting `scroll_anchor` until the viewport reaches the bottom.
pub(super) fn scroll_down_anchored(state: &mut InteractiveState, lines: usize, max_scroll: usize) {
    let anchor = state.scroll_anchor.load(Ordering::Relaxed);
    let total = state.scroll_offset.saturating_add(anchor).min(max_scroll);
    let next_total = total.saturating_sub(lines);
    apply_anchored_scroll(state, anchor, next_total);
}


/// Context for an active tool approval request awaiting user decision.
pub struct PendingApproval {
    pub tool_name: String,
    pub args: serde_json::Map<String, serde_json::Value>,
    pub reason: String,
    pub preview: Option<String>,
    pub reply_tx: tokio::sync::oneshot::Sender<bool>,
}

/// Interactive broker dispatching tool approval requests to the TUI event loop.
pub struct InteractiveApprovalBroker {
    tx: tokio::sync::mpsc::UnboundedSender<AgentSignal>,
    approval_lock: Arc<tokio::sync::Mutex<()>>,
    active_cancel: Option<Arc<Mutex<Option<CancellationToken>>>>,
}

impl InteractiveApprovalBroker {
    pub(crate) fn new(tx: tokio::sync::mpsc::UnboundedSender<AgentSignal>) -> Self {
        Self {
            tx,
            approval_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_cancel: None,
        }
    }

    pub(crate) fn with_active_cancel(
        mut self,
        slot: Arc<Mutex<Option<CancellationToken>>>,
    ) -> Self {
        self.active_cancel = Some(slot);
        self
    }
}

#[async_trait::async_trait]
impl mehh_coding_agent::tool_inspection::ApprovalHandler for InteractiveApprovalBroker {
    async fn request_approval(
        &self,
        ctx: &mehh_coding_agent::tool_inspection::ToolInspectionContext,
        reason: &str,
        preview: Option<&str>,
    ) -> bool {
        let cancel_opt = self
            .active_cancel
            .as_ref()
            .and_then(|slot| mehh_ai::lock_recover(slot).clone());
        if cancel_opt.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return false;
        }
        let _guard = match cancel_opt {
            Some(ref cancel) => tokio::select! {
                biased;
                _ = cancel.cancelled() => return false,
                guard = self.approval_lock.lock() => guard,
            },
            None => self.approval_lock.lock().await,
        };
        let cancel_opt = self
            .active_cancel
            .as_ref()
            .and_then(|slot| mehh_ai::lock_recover(slot).clone());
        if cancel_opt.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return false;
        }
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let pending = PendingApproval {
            tool_name: ctx.tool_name.clone(),
            args: ctx.args.clone(),
            reason: reason.to_string(),
            preview: preview.map(str::to_string),
            reply_tx,
        };
        if self
            .tx
            .send(AgentSignal::ToolApprovalRequest(Box::new(pending)))
            .is_err()
        {
            return false;
        }
        match cancel_opt {
            Some(cancel) => tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                res = reply_rx => res.unwrap_or(false),
            },
            None => reply_rx.await.unwrap_or(false),
        }
    }
}

/// Encapsulated transcript log keeping item revisions synchronized on every mutation.
#[derive(Debug, Clone)]
pub struct TranscriptLog {
    items: Vec<TranscriptItem>,
    revisions: Vec<u64>,
    next_revision: u64,
    diff_revision: u64,
}

impl Default for TranscriptLog {
    fn default() -> Self {
        Self::new()
    }
}

impl std::ops::Deref for TranscriptLog {
    type Target = [TranscriptItem];

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl std::ops::Index<usize> for TranscriptLog {
    type Output = TranscriptItem;

    fn index(&self, index: usize) -> &Self::Output {
        &self.items[index]
    }
}

impl<'a> IntoIterator for &'a TranscriptLog {
    type Item = &'a TranscriptItem;
    type IntoIter = std::slice::Iter<'a, TranscriptItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

impl TranscriptLog {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            revisions: Vec::new(),
            next_revision: 1,
            diff_revision: 1,
        }
    }

    pub fn revisions(&self) -> &[u64] {
        &self.revisions
    }

    pub fn revision_of(&self, idx: usize) -> Option<u64> {
        self.revisions.get(idx).copied()
    }

    pub(crate) fn diff_revision(&self) -> u64 {
        self.diff_revision
    }

    fn bump_diff_revision(&mut self) {
        self.diff_revision = self.diff_revision.wrapping_add(1).max(1);
    }

    fn item_affects_diff_ledger(item: &TranscriptItem) -> bool {
        matches!(item, TranscriptItem::ToolCall { .. } | TranscriptItem::User(_))
    }

    fn alloc_revision(&mut self) -> u64 {
        let rev = self.next_revision;
        self.next_revision = self.next_revision.wrapping_add(1).max(1);
        rev
    }

    fn sync_revisions_len(&mut self) {
        if self.revisions.len() > self.items.len() {
            self.revisions.truncate(self.items.len());
        }
        while self.revisions.len() < self.items.len() {
            let rev = self.alloc_revision();
            self.revisions.push(rev);
        }
    }

    pub(crate) fn push(&mut self, item: TranscriptItem) -> usize {
        if Self::item_affects_diff_ledger(&item) {
            self.bump_diff_revision();
        }
        self.items.push(item);
        self.sync_revisions_len();
        self.items.len().saturating_sub(1)
    }

    pub(crate) fn pop(&mut self) -> Option<TranscriptItem> {
        let popped = self.items.pop()?;
        if Self::item_affects_diff_ledger(&popped) {
            self.bump_diff_revision();
        }
        if self.revisions.len() > self.items.len() {
            self.revisions.truncate(self.items.len());
        }
        Some(popped)
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        if len < self.items.len() {
            self.bump_diff_revision();
        }
        self.items.truncate(len);
        if self.revisions.len() > len {
            self.revisions.truncate(len);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.bump_diff_revision();
        self.items.clear();
        self.revisions.clear();
    }

    pub(crate) fn replace(&mut self, items: Vec<TranscriptItem>) {
        self.bump_diff_revision();
        self.items = items;
        self.revisions.clear();
        self.sync_revisions_len();
    }

    pub(crate) fn drain_prefix(&mut self, count: usize) {
        let clamped = count.min(self.items.len());
        if clamped > 0 {
            self.bump_diff_revision();
        }
        self.items.drain(..clamped);
        if self.revisions.len() >= clamped {
            self.revisions.drain(..clamped);
            if self.revisions.len() != self.items.len() {
                self.sync_revisions_len();
            }
        } else {
            self.revisions.clear();
            self.sync_revisions_len();
        }
    }

    pub(crate) fn pop_last_matching<F>(&mut self, mut pred: F) -> Option<(usize, TranscriptItem)>
    where
        F: FnMut(&TranscriptItem) -> bool,
    {
        let idx = self.items.iter().rposition(&mut pred)?;
        let item = self.items.remove(idx);
        self.bump_diff_revision();
        if idx < self.revisions.len() {
            self.revisions.remove(idx);
        }
        self.sync_revisions_len();
        Some((idx, item))
    }

    pub(crate) fn bump_revision(&mut self, idx: usize) -> Option<u64> {
        if idx >= self.items.len() {
            return None;
        }
        if Self::item_affects_diff_ledger(&self.items[idx]) {
            self.bump_diff_revision();
        }
        self.sync_revisions_len();
        let rev = self.alloc_revision();
        self.revisions[idx] = rev;
        Some(rev)
    }

    pub(crate) fn get_mut(&mut self, idx: usize) -> Option<&mut TranscriptItem> {
        if idx >= self.items.len() {
            return None;
        }
        let _ = self.bump_revision(idx);
        self.items.get_mut(idx)
    }

    pub(crate) fn get_mut_raw(&mut self, idx: usize) -> Option<&mut TranscriptItem> {
        self.items.get_mut(idx)
    }
}

/// State managed by the interactive mode session.
pub struct InteractiveState {
    pub items: TranscriptLog,
    pub status: Option<String>,
    pub is_busy: bool,
    pub loader: Loader,
    pub(crate) cat_frame: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cache_write_tokens: u64,
    pub total_cost: f64,
    pub selector: Option<Selector>,
    pub(crate) jobs: crate::jobs::Jobs,
    pub pending_approval: Option<PendingApproval>,
    pub mcp_summaries: Vec<McpConnectionSummary>,
    pub theme: Theme,
    pub(crate) builtin_themes_only: bool,
    pub keybindings: Keybindings,
    pub scroll_offset: usize,
    pub last_max_scroll: AtomicUsize,
    pub(crate) prev_transcript_len: AtomicUsize,
    pub(crate) scroll_anchor: AtomicUsize,
    pub(crate) last_render_layout: AtomicUsize,
    pub(crate) turn_started_at: Mutex<Option<std::time::Instant>>,
    pub(crate) turn_completed_at: Mutex<Option<std::time::Instant>>,
    pub(crate) thinking_expanded: bool,
    pub(crate) tools_expanded: bool,
    pub(crate) side_rail_visible: bool,
    pub(crate) rail_pinned: bool,
    pub(crate) inspector: crate::render::inspector::Inspector,
    pub(crate) branch_label: Option<String>,
    pub(crate) turn_edits: (usize, usize),
    pub(crate) turn_output_start: u64,
    pub(crate) thinking_elapsed: Mutex<std::collections::HashMap<usize, u64>>,
    pub last_prompt_text: Option<String>,
    /// Whether `last_prompt_text` may be skill/template-expanded when `/retry`
    /// replays it. `false` after a `//`-escaped literal submission, whose
    /// replay must stay literal just like the original send.
    pub last_prompt_expand_input: bool,
    /// Full expanded prompt of the current turn (expanded text + blocks from
    /// `@file` expansion). Kept as one value so the two cannot drift apart.
    /// Overflow auto-retries must resend this, not the raw submitted text.
    pub last_prompt_content: Option<(Arc<str>, Arc<[UserContentBlock]>)>,
    pub overflow_retry_streak: u8,
    pub turn_start_idx: Option<usize>,
    pub last_turn_error: Option<String>,
    /// File that settings changes are written to. `None` uses the global settings file.
    pub settings_file: Option<PathBuf>,
    /// File that credentials are written to. `None` uses the default auth file.
    pub auth_file: Option<PathBuf>,
    /// File that custom provider configs are loaded from/saved to. `None` uses default `models.json`.
    pub models_file: Option<PathBuf>,
    /// File that cached discovered provider models are stored in. `None` uses default `discovered-models.json`.
    pub discovered_models_file: Option<PathBuf>,
    /// Active inline modal input state (`SelectorKind::ConnectInput`).
    pub connect_input: Option<ConnectInputState>,
    /// Target provider ID selected in `/connect` when picking auth method (`SelectorKind::ConnectMethod`).
    pub connect_provider_target: Option<String>,
    /// Clickable UI regions collected during the most recent frame render.
    pub click_regions: Mutex<Vec<ClickRegion>>,
    /// Queued background model refresh provider triggered by slash commands.
    pub pending_model_refresh: Option<String>,
    /// Whether completing the pending model refresh should open `/model`.
    pub pending_open_model_picker: bool,
    /// Cached count of connected providers for frame rendering without disk polling.
    pub connected_provider_count: usize,
    /// Non-blocking background model-discovery banner shown even when idle.
    pub discovery_status: Option<String>,
    /// True when the active discovery batch was triggered automatically on startup.
    pub(crate) discovery_is_background_auto: bool,
    /// Monotonic generation ID for active model discovery batch; stale completions are ignored.
    pub discovery_batch_id: u64,
    /// Number of in-flight provider discovery tasks in the active batch.
    pub discovery_pending: usize,
    /// Whether the active discovery batch should open `/model` once all tasks complete.
    pub discovery_open_picker: bool,
    /// Abort handles for active model discovery tasks so cancelling/disconnecting aborts them.
    pub discovery_handles: Vec<tokio::task::AbortHandle>,
    /// Shared cancellation token for the active discovery batch (aborts spawned blocking work too).
    pub discovery_cancel: Option<CancellationToken>,
    /// Reusable hardened HTTP client for live model discovery.
    pub(super) discovery_client: Option<reqwest::Client>,
    /// Abort handles for active agent turn/compaction background tasks.
    pub(crate) turn_handles: Vec<tokio::task::AbortHandle>,
    /// Monotonic generation ID for active foreground prep/compaction/tree op; stale signals are ignored.
    pub(crate) active_fg_op_gen: u64,
    pub(super) transcript_cache: Mutex<TranscriptCache>,
    pub(super) cached_ctx_tokens: Mutex<Option<CachedContextTokens>>,
    /// Original theme saved while `/theme` picker previews choices live.
    pub(crate) theme_preview_restore: Option<Theme>,
    /// Cached parsed themes during `/theme` live preview so arrow navigation avoids disk re-reads.
    pub(crate) theme_preview_cache: std::collections::HashMap<String, Theme>,
    /// Monotonic counter bumped whenever the active theme changes or reloads.
    pub(crate) theme_generation: u64,
    /// Monotonic counter bumped whenever `selector` opens, closes, or is replaced.
    pub(crate) modal_generation: u64,
    /// Snapshot of `modal_generation` recorded when `click_regions` were last rendered.
    pub(crate) rendered_modal_generation: std::sync::atomic::AtomicU64,
    /// Monotonic counter bumped whenever editor autocomplete changes or clears.
    pub(crate) autocomplete_generation: u64,
    /// Snapshot of `autocomplete_generation` recorded when `click_regions` were last rendered.
    pub(crate) rendered_autocomplete_generation: std::sync::atomic::AtomicU64,
    /// Draft text saved when `@file` expansion fails asynchronously during turn preparation.
    pub(crate) pending_restore_editor_text: Option<String>,
    /// Clipboard images staged for the next submitted prompt (`Ctrl+V` / `Alt+V`).
    pub pending_images: Vec<mehh_ai::ImageContent>,
    /// Staged clipboard images saved when turn preparation fails asynchronously.
    pub(crate) pending_restore_images: Vec<mehh_ai::ImageContent>,
    /// Abort handle for the currently active foreground preparation / compaction / tree op.
    pub(crate) fg_op_handle: Option<tokio::task::AbortHandle>,
    /// True when the active foreground turn preparation took dirty MCP tools for refresh.
    pub(crate) fg_prep_had_mcp_refresh: bool,
    /// Background task abort handles spawned while draining signals between UI ticks.
    pub(crate) pending_bg_handles: Vec<tokio::task::AbortHandle>,
    /// Timestamp when the active tool approval prompt was first painted on screen.
    pub(crate) approval_first_rendered_at: Option<std::time::Instant>,
    pub(crate) denial_guidance: Option<String>,
    /// Terminal escape sequences (e.g., OSC 52 clipboard fallback) queued for synchronized
    /// flushing through the active `Terminal` between frames.
    pub pending_terminal_sequences: std::collections::VecDeque<String>,
    pub terminal_focused: bool,
    /// Set by `drain_agent_signals_report_async` when `FileCompletionWarmed` arrives during key drain.
    pub(crate) file_completion_warmed: bool,
    /// Queued background MCP reconnect required after sandbox, settings, session switch, or `/reload`.
    pub(crate) pending_mcp_reconnect: Option<PendingMcpReconnect>,
    /// Monotonic generation ID for active background MCP reconnect; stale completions are closed and dropped.
    pub(crate) mcp_reconnect_generation: u64,
    /// Abort handle for the most recently spawned MCP reconnect task.
    pub(crate) mcp_reconnect_handle: Option<tokio::task::AbortHandle>,
    /// True when the active background MCP reconnect enforces fail-closed client eviction (`drop_on_failure = true`).
    pub(crate) mcp_reconnect_fail_closed: bool,
    /// True when initial interactive startup MCP connections are still running in the background.
    pub mcp_connecting: bool,
    /// Monotonic generation ID for startup MCP connection; stale completions after Esc/Ctrl+C are closed and dropped.
    pub(crate) startup_mcp_generation: u64,
    /// Sandbox snapshot captured when the background startup MCP connect task was spawned.
    pub(crate) startup_mcp_sandbox_snapshot:
        Option<(mehh_sandbox::SandboxConfig, bool)>,
    /// True when `/reload` ran while startup MCP connections were still in flight.
    pub(crate) startup_mcp_reload_requested: bool,
    /// Prompt `(trimmed, submitted, expand_input)` submitted before startup MCP connections finished.
    pub(crate) pending_startup_prompt: Option<(String, String, bool)>,
    /// Draft images stashed when a `/retry` prompt is deferred behind MCP startup/reconnect.
    pub(crate) deferred_retry_draft_images: Option<Vec<mehh_ai::ImageContent>>,
    /// Completed startup MCP connection `(generation, result)` stashed while draining signals between events.
    pub(crate) pending_startup_mcp:
        Option<(u64, Result<mehh_coding_agent::mcp_manager::McpManager, String>)>,
    pub(crate) cached_custom_provider_ids: Option<Vec<String>>,
    pub(crate) cached_available_themes: Option<Vec<String>>,
    pub(crate) cached_model_items:
        Option<(std::time::Instant, Vec<mehh_tui::SelectItem>)>,
    pub(crate) cached_resume_items: CachedResumeItems,
    pub(crate) autocomplete_cache_epoch: u64,
    pub(crate) autocomplete_warming: AutocompleteWarmState,
    pub(crate) change_ledger_cache: Mutex<ChangeLedgerCache>,
    pub(crate) streaming_append_only: Option<(usize, u64)>,
    pub(super) cached_compact_cwd: Mutex<Option<(PathBuf, usize, String)>>,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct AutocompleteWarmState {
    pub(crate) models: bool,
    pub(crate) resume: bool,
    pub(crate) custom_providers: bool,
    pub(crate) themes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangeLedgerKey {
    pub(crate) transcript_len: usize,
    pub(crate) turn_start_idx: Option<usize>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) diff_revision: u64,
}

pub(crate) struct CachedChangeLedger {
    pub(crate) key: ChangeLedgerKey,
    pub(crate) summary: Arc<crate::render::rail::ChangeSummary>,
}

#[derive(Default)]
pub(crate) struct ChangeLedgerCache {
    pub(crate) chat: Option<CachedChangeLedger>,
    pub(crate) turn: Option<CachedChangeLedger>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingMcpReconnect {
    Sandbox { announce: bool },
    FullReload,
}

impl InteractiveState {
    /// Queues an MCP reconnect without letting narrower requests clobber broader ones.
    pub(crate) fn queue_mcp_reconnect(&mut self, next: PendingMcpReconnect) {
        match (&mut self.pending_mcp_reconnect, next) {
            (Some(PendingMcpReconnect::FullReload), _) => {}
            (slot, PendingMcpReconnect::FullReload) => {
                *slot = Some(PendingMcpReconnect::FullReload);
            }
            (
                Some(PendingMcpReconnect::Sandbox { announce }),
                PendingMcpReconnect::Sandbox {
                    announce: next_announce,
                },
            ) => {
                *announce |= next_announce;
            }
            (slot @ None, next) => {
                *slot = Some(next);
            }
        }
    }

    /// Cancels any active MCP reconnect task and advances generation so stale completions discard.
    pub(crate) fn cancel_active_mcp_reconnect(&mut self) {
        self.mcp_reconnect_generation = self.mcp_reconnect_generation.wrapping_add(1);
        self.mcp_reconnect_fail_closed = false;
        if let Some(handle) = self.mcp_reconnect_handle.take() {
            handle.abort();
        }
    }

    pub fn new(mcp_summaries: Vec<McpConnectionSummary>, settings: &Settings) -> Self {
        Self::new_with_theme_policy(mcp_summaries, settings, false)
    }

    pub(crate) fn new_with_theme_policy(
        mcp_summaries: Vec<McpConnectionSummary>,
        settings: &Settings,
        builtin_themes_only: bool,
    ) -> Self {
        Self {
            items: TranscriptLog::new(),
            status: None,
            is_busy: false,
            loader: Loader::new("Thinking..."),
            cat_frame: 0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cache_read_tokens: 0,
            total_cache_write_tokens: 0,
            total_cost: 0.0,
            selector: None,
            jobs: Default::default(),
            pending_approval: None,
            mcp_summaries,
            theme: Self::load_theme(settings.theme.as_deref(), builtin_themes_only),
            builtin_themes_only,
            keybindings: Keybindings::default_bindings(),
            scroll_offset: 0,
            last_max_scroll: AtomicUsize::new(0),
            prev_transcript_len: AtomicUsize::new(0),
            scroll_anchor: AtomicUsize::new(0),
            last_render_layout: AtomicUsize::new(usize::MAX),
            turn_started_at: Mutex::new(None),
            turn_completed_at: Mutex::new(None),
            thinking_expanded: false,
            tools_expanded: false,
            side_rail_visible: true,
            rail_pinned: false,
            inspector: Default::default(),
            branch_label: None,
            turn_edits: (0, 0),
            turn_output_start: 0,
            thinking_elapsed: Mutex::new(std::collections::HashMap::new()),
            last_prompt_text: None,
            last_prompt_expand_input: true,
            last_prompt_content: None,
            overflow_retry_streak: 0,
            turn_start_idx: None,
            last_turn_error: None,
            settings_file: None,
            auth_file: None,
            models_file: None,
            discovered_models_file: None,
            connect_input: None,
            connect_provider_target: None,
            click_regions: Mutex::new(Vec::new()),
            pending_model_refresh: None,
            pending_open_model_picker: false,
            connected_provider_count: 0,
            discovery_status: None,
            discovery_is_background_auto: false,
            discovery_batch_id: 0,
            discovery_pending: 0,
            discovery_open_picker: false,
            discovery_handles: Vec::new(),
            discovery_cancel: None,
            discovery_client: None,
            turn_handles: Vec::new(),
            active_fg_op_gen: 0,
            transcript_cache: Mutex::new(Vec::new()),
            cached_ctx_tokens: Mutex::new(None),
            theme_preview_restore: None,
            theme_preview_cache: std::collections::HashMap::new(),
            theme_generation: 0,
            modal_generation: 0,
            rendered_modal_generation: std::sync::atomic::AtomicU64::new(0),
            autocomplete_generation: 0,
            rendered_autocomplete_generation: std::sync::atomic::AtomicU64::new(0),
            pending_restore_editor_text: None,
            pending_images: Vec::new(),
            pending_restore_images: Vec::new(),
            fg_op_handle: None,
            fg_prep_had_mcp_refresh: false,
            pending_bg_handles: Vec::new(),
            approval_first_rendered_at: None,
            denial_guidance: None,
            pending_terminal_sequences: std::collections::VecDeque::new(),
            terminal_focused: true,
            file_completion_warmed: false,
            pending_mcp_reconnect: None,
            mcp_reconnect_generation: 0,
            mcp_reconnect_handle: None,
            mcp_reconnect_fail_closed: false,
            mcp_connecting: false,
            startup_mcp_generation: 0,
            startup_mcp_sandbox_snapshot: None,
            startup_mcp_reload_requested: false,
            pending_startup_prompt: None,
            deferred_retry_draft_images: None,
            pending_startup_mcp: None,
            cached_custom_provider_ids: None,
            cached_available_themes: Self::initial_theme_cache(builtin_themes_only),
            cached_model_items: None,
            cached_resume_items: None,
            autocomplete_cache_epoch: 0,
            autocomplete_warming: AutocompleteWarmState::default(),
            change_ledger_cache: Mutex::new(ChangeLedgerCache::default()),
            streaming_append_only: None,
            cached_compact_cwd: Mutex::new(None),
        }
    }

    pub fn push_item(&mut self, item: TranscriptItem) {
        let _ = self.items.push(item);
    }

    /// Approximate decoded byte size of staged clipboard images.
    pub fn pending_images_bytes(&self) -> usize {
        self.pending_images
            .iter()
            .map(|img| img.data.len() / 4 * 3)
            .sum()
    }

    /// Validates and stages raw PNG bytes read from the clipboard for the next prompt.
    pub fn push_pasted_png(&mut self, png_bytes: Vec<u8>) -> Result<(usize, usize), String> {
        const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
        let validated = mehh_coding_agent::clipboard::validate_png_bytes(png_bytes).map_err(|e| e.to_string())?;
        if self.pending_images_bytes().saturating_add(validated.len()) > MAX_TOTAL_BYTES {
            return Err("Total attached images exceed the 32 MiB limit.".to_string());
        }
        let size = validated.len();
        self.pending_images.push(mehh_ai::ImageContent {
            data: mehh_coding_agent::clipboard::base64_encode(&validated),
            mime_type: "image/png".to_string(),
        });
        Ok((self.pending_images.len(), size))
    }

    /// Prepends restored images from a failed turn prep ahead of any newly staged images,
    /// preserving the 32 MiB total cap. Returns the count dropped if the cap was exceeded.
    pub(crate) fn restore_pending_images(
        &mut self,
        restored: Vec<mehh_ai::ImageContent>,
    ) -> usize {
        const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
        if restored.is_empty() {
            return 0;
        }
        let existing = std::mem::take(&mut self.pending_images);
        let mut total = 0usize;
        let mut dropped = 0usize;
        for img in restored.into_iter().chain(existing) {
            let approx = img.data.len() / 4 * 3;
            if total.saturating_add(approx) > MAX_TOTAL_BYTES {
                dropped += 1;
                continue;
            }
            total = total.saturating_add(approx);
            self.pending_images.push(img);
        }
        dropped
    }

    pub fn pop_item(&mut self) -> Option<TranscriptItem> {
        let popped = self.items.pop()?;
        self.streaming_append_only = None;
        mehh_ai::lock_recover(&self.transcript_cache).truncate(self.items.len());
        Some(popped)
    }

    pub fn truncate_items(&mut self, len: usize) {
        self.items.truncate(len);
        self.streaming_append_only = None;
        mehh_ai::lock_recover(&self.transcript_cache).truncate(len);
    }

    pub fn clear_items(&mut self) {
        self.items.clear();
        self.streaming_append_only = None;
        mehh_ai::lock_recover(&self.transcript_cache).clear();
        *mehh_ai::lock_recover(&self.change_ledger_cache) = ChangeLedgerCache::default();
    }

    pub fn replace_items(&mut self, items: Vec<TranscriptItem>) {
        self.items.replace(items);
        self.streaming_append_only = None;
        mehh_ai::lock_recover(&self.transcript_cache).clear();
        *mehh_ai::lock_recover(&self.change_ledger_cache) = ChangeLedgerCache::default();
    }

    pub(crate) fn item_mut(&mut self, idx: usize) -> Option<&mut TranscriptItem> {
        if idx >= self.items.len() {
            return None;
        }
        self.streaming_append_only = None;
        if let Some(Some(entry)) = mehh_ai::lock_recover(&self.transcript_cache).get_mut(idx) {
            entry.streaming_md = None;
        }
        self.items.get_mut(idx)
    }

    pub(crate) fn mutate_item_text_append<F>(&mut self, idx: usize, f: F)
    where
        F: FnOnce(&mut TranscriptItem) -> bool,
    {
        let Some(item) = self.items.get_mut_raw(idx) else {
            return;
        };
        if f(item) {
            if let Some(rev) = self.items.bump_revision(idx) {
                self.streaming_append_only = Some((idx, rev));
            }
        }
    }

    pub(crate) fn pop_last_matching_item<F>(&mut self, pred: F) -> Option<TranscriptItem>
    where
        F: FnMut(&TranscriptItem) -> bool,
    {
        let (removed_idx, item) = self.items.pop_last_matching(pred)?;
        self.streaming_append_only = None;
        mehh_ai::lock_recover(&self.transcript_cache).truncate(removed_idx);
        if let Some(idx) = self.turn_start_idx {
            self.turn_start_idx = if idx > removed_idx {
                Some(idx - 1)
            } else if idx == removed_idx {
                None
            } else {
                Some(idx)
            };
        }
        let mut te = mehh_ai::lock_recover(&self.thinking_elapsed);
        *te = te
            .drain()
            .filter_map(|(k, v)| {
                if k < removed_idx {
                    Some((k, v))
                } else if k > removed_idx {
                    Some((k - 1, v))
                } else {
                    None
                }
            })
            .collect();
        Some(item)
    }

    pub(crate) fn bump_item_revision(&mut self, idx: usize) {
        if idx >= self.items.len() {
            return;
        }
        self.streaming_append_only = None;
        if let Some(Some(entry)) = mehh_ai::lock_recover(&self.transcript_cache).get_mut(idx) {
            entry.streaming_md = None;
        }
        let _ = self.items.bump_revision(idx);
    }

    pub(crate) fn bound_items_after_compaction(&mut self) {
        if self.items.len() <= MAX_POST_COMPACTION_ITEMS {
            return;
        }
        self.streaming_append_only = None;
        let excess = self.items.len() - MAX_POST_COMPACTION_ITEMS;
        self.items.drain_prefix(excess);
        let mut cache = mehh_ai::lock_recover(&self.transcript_cache);
        if cache.len() >= excess {
            cache.drain(..excess);
        } else {
            cache.clear();
        }
        drop(cache);
        self.turn_start_idx = self.turn_start_idx.and_then(|idx| idx.checked_sub(excess));
        let mut te = mehh_ai::lock_recover(&self.thinking_elapsed);
        *te = te
            .drain()
            .filter_map(|(k, v)| k.checked_sub(excess).map(|nk| (nk, v)))
            .collect();
    }

    pub(crate) fn set_cached_custom_providers_from_registry(
        &mut self,
        reg: &mehh_coding_agent::models_config::ModelRegistry,
    ) {
        let mut custom_ids: Vec<String> = reg
            .provider_configs()
            .keys()
            .filter(|id| {
                !mehh_ai::KNOWN_PROVIDERS
                    .iter()
                    .any(|spec| spec.id.eq_ignore_ascii_case(id))
            })
            .cloned()
            .collect();
        custom_ids.sort();
        self.cached_custom_provider_ids = Some(custom_ids);
    }

    pub(crate) fn bump_modal_generation(&mut self) {
        self.modal_generation = self.modal_generation.wrapping_add(1);
    }

    pub(crate) fn bump_autocomplete_generation(&mut self) {
        self.autocomplete_generation = self.autocomplete_generation.wrapping_add(1);
    }

    pub(crate) fn begin_busy_operation(&mut self, status: impl Into<String>) {
        self.is_busy = true;
        self.status = Some(status.into());
        *mehh_ai::lock_recover(&self.turn_started_at) = Some(std::time::Instant::now());
        *mehh_ai::lock_recover(&self.turn_completed_at) = None;
    }

    pub fn has_tool_approval(&self) -> bool {
        self.pending_approval
            .as_ref()
            .is_some_and(|p| !p.reply_tx.is_closed())
    }

    /// Drops an orphaned approval prompt if the caller already timed out or cancelled (`reply_tx.is_closed()`),
    /// or if a `ToolApproval` selector remains open without a live `pending_approval`.
    pub(crate) fn prune_stale_tool_approval(&mut self) -> bool {
        let is_closed = self
            .pending_approval
            .as_ref()
            .is_some_and(|p| p.reply_tx.is_closed());
        let is_orphaned_selector = self.pending_approval.is_none()
            && self
                .selector
                .as_ref()
                .is_some_and(|s| s.kind == SelectorKind::ToolApproval);
        if !is_closed && !is_orphaned_selector {
            return false;
        }
        self.pending_approval = None;
        self.denial_guidance = None;
        self.approval_first_rendered_at = None;
        if self
            .selector
            .as_ref()
            .is_some_and(|s| s.kind == SelectorKind::ToolApproval)
        {
            self.selector = None;
            self.bump_modal_generation();
        }
        true
    }

    fn initial_theme_cache(builtin_only: bool) -> Option<Vec<String>> {
        builtin_only.then(|| Theme::PRESETS.iter().map(|s| s.to_string()).collect())
    }

    pub(crate) fn load_theme(name: Option<&str>, builtin_only: bool) -> Theme {
        if builtin_only {
            Theme::from_name(name.unwrap_or("dark")).with_color_profile(mehh_tui::ColorProfile::from_env())
        } else {
            Theme::load_for_terminal(name)
        }
    }

    pub(crate) fn try_load_theme(&self, name: &str) -> Result<Theme, String> {
        if !self.builtin_themes_only {
            return Theme::try_load_for_terminal(name);
        }
        if !Theme::PRESETS.contains(&name.to_ascii_lowercase().as_str()) {
            return Err("Custom themes are disabled by --no-themes".into());
        }
        Ok(Self::load_theme(Some(name), true))
    }

    pub(crate) fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.theme_generation = self.theme_generation.wrapping_add(1);
    }

    pub(crate) fn toggle_rail(&mut self) {
        let layout = self.last_render_layout.load(Ordering::Relaxed);
        let visible = if layout == usize::MAX {
            self.side_rail_visible
        } else {
            self.rail_pinned || layout & RAIL_LAYOUT_BIT != 0
        };
        self.side_rail_visible = !visible;
        self.rail_pinned = !visible;
        self.last_render_layout.store(usize::MAX, Ordering::Relaxed);
    }

    pub fn close_modal(&mut self) {
        self.prune_stale_tool_approval();
        if self.has_tool_approval() {
            return;
        }
        if self.selector.take().is_some() {
            self.jobs.view = Default::default();
            self.bump_modal_generation();
        }
        self.connect_input = None;
        self.connect_provider_target = None;
        self.approval_first_rendered_at = None;
        self.theme_preview_cache.clear();
        if let Some(orig) = self.theme_preview_restore.take() {
            self.set_theme(orig);
        }
    }

    /// Opens `selector` unless a mandatory tool-approval prompt is currently active.
    pub fn open_modal(&mut self, selector: Selector) -> bool {
        self.prune_stale_tool_approval();
        if self.has_tool_approval() {
            return false;
        }
        if selector.kind != SelectorKind::ConnectInput {
            self.connect_input = None;
        }
        if selector.kind != SelectorKind::ConnectMethod {
            self.connect_provider_target = None;
        }
        if selector.kind != SelectorKind::Theme {
            self.theme_preview_cache.clear();
            if let Some(orig) = self.theme_preview_restore.take() {
                self.set_theme(orig);
            }
        }
        self.selector = Some(selector);
        self.bump_modal_generation();
        true
    }

    /// Resets transient transcript, cache, scroll, elapsed, and approval render metadata
    /// on session switch, new session, branch navigation, or transcript clear.
    pub(crate) fn reset_transcript_metadata(&mut self) {
        self.inspector.close();
        self.turn_edits = (0, 0);
        self.turn_output_start = 0;
        self.branch_label = None;
        self.cat_frame = 0;
        self.total_input_tokens = 0;
        self.total_output_tokens = 0;
        self.total_cache_read_tokens = 0;
        self.total_cache_write_tokens = 0;
        self.total_cost = 0.0;
        self.scroll_offset = 0;
        self.last_max_scroll.store(0, Ordering::Relaxed);
        self.prev_transcript_len.store(0, Ordering::Relaxed);
        self.scroll_anchor.store(0, Ordering::Relaxed);
        self.last_render_layout.store(usize::MAX, Ordering::Relaxed);
        *mehh_ai::lock_recover(&self.turn_started_at) = None;
        *mehh_ai::lock_recover(&self.turn_completed_at) = None;
        mehh_ai::lock_recover(&self.thinking_elapsed).clear();
        self.last_prompt_text = None;
        self.last_prompt_expand_input = true;
        self.last_prompt_content = None;
        self.pending_images.clear();
        self.pending_restore_images.clear();
        self.overflow_retry_streak = 0;
        self.turn_start_idx = None;
        self.last_turn_error = None;
        self.pending_startup_prompt = None;
        self.deferred_retry_draft_images = None;
        self.approval_first_rendered_at = None;
        self.streaming_append_only = None;
        mehh_ai::lock_recover(&self.transcript_cache).clear();
        *mehh_ai::lock_recover(&self.change_ledger_cache) = ChangeLedgerCache::default();
        self.invalidate_autocomplete_caches();
        self.invalidate_context_tokens();
    }

    pub(crate) fn invalidate_autocomplete_caches(&mut self) {
        self.autocomplete_cache_epoch = self.autocomplete_cache_epoch.wrapping_add(1);
        self.cached_model_items = None;
        self.cached_resume_items = None;
        self.cached_custom_provider_ids = None;
        self.cached_available_themes = Self::initial_theme_cache(self.builtin_themes_only);
    }

    /// Aborts any in-flight discovery batch and advances `discovery_batch_id` so late results are dropped.
    pub fn cancel_active_discovery(&mut self) {
        if let Some(tok) = self.discovery_cancel.take() {
            tok.cancel();
        }
        for handle in self.discovery_handles.drain(..) {
            handle.abort();
        }
        self.discovery_batch_id = self.discovery_batch_id.wrapping_add(1);
        self.discovery_pending = 0;
        self.discovery_open_picker = false;
        self.discovery_status = None;
        self.discovery_is_background_auto = false;
    }

    pub(crate) fn invalidate_context_tokens(&self) {
        let mut guard = self
            .cached_ctx_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

impl InteractiveState {
    pub(crate) fn push_turn_handle(&mut self, handle: tokio::task::AbortHandle) {
        self.turn_handles.retain(|h| !h.is_finished());
        self.turn_handles.push(handle);
    }

    pub(crate) fn abort_turn_tasks(&mut self) {
        if let Some(h) = self.fg_op_handle.take() {
            h.abort();
        }
        for handle in self.turn_handles.drain(..) {
            handle.abort();
        }
        for handle in self.pending_bg_handles.drain(..) {
            handle.abort();
        }
    }

    pub(crate) fn recompute_usage_totals(&mut self, session: &AgentSession) {
        self.total_input_tokens = 0;
        self.total_output_tokens = 0;
        self.total_cache_read_tokens = 0;
        self.total_cache_write_tokens = 0;
        self.total_cost = 0.0;
        for entry in session.session().active_path_entries() {
            let usage = match &entry.kind {
                SessionEntryKind::Message {
                    message: Message::Assistant(a),
                } => Some(&a.usage),
                SessionEntryKind::Usage { usage, .. } => Some(usage),
                _ => None,
            };
            if let Some(u) = usage {
                let turn_in = u
                    .input
                    .saturating_add(u.cache_read)
                    .saturating_add(u.cache_write);
                self.total_input_tokens = self.total_input_tokens.saturating_add(turn_in);
                self.total_cache_read_tokens =
                    self.total_cache_read_tokens.saturating_add(u.cache_read);
                self.total_cache_write_tokens =
                    self.total_cache_write_tokens.saturating_add(u.cache_write);
                self.total_output_tokens = self.total_output_tokens.saturating_add(u.output);
                if u.cost.total.is_finite() {
                    self.total_cost += u.cost.total;
                }
            }
        }
    }
}

/// Rebuilds transcript items and recomputes token/cost totals from the active session branch.
pub(crate) fn branch_label(session: &AgentSession) -> Option<String> {
    use std::io::Read;
    if !session.trusted { return None; }
    let git = session.cwd.join(".git");
    if !git.symlink_metadata().ok()?.is_dir() { return None; }
    let head = git.join("HEAD");
    if !head.symlink_metadata().ok()?.is_file() { return None; }
    let mut s = String::new();
    std::fs::File::open(head).ok()?.take(512).read_to_string(&mut s).ok()?;
    let branch = s.trim().strip_prefix("ref: refs/heads/")?;
    Some(mehh_tui::sanitize_terminal_text(branch, false))
}

pub(super) fn sync_state_from_session(state: &mut InteractiveState, session: &AgentSession) {
    state.reset_transcript_metadata();
    state.branch_label = branch_label(session);
    state.replace_items(rebuild_transcript_items(session));
    // Only real user messages on the selected branch can be retried. Saved text
    // already contains any expanded template and file content.
    if let Some(user) = session.session().active_path_entries().into_iter().rev()
        .find_map(|entry| match &entry.kind {
            SessionEntryKind::Message { message: Message::User(user) } => Some(user),
            _ => None,
        })
    {
        let text = mehh_coding_agent::todo::strip_working_checklist_display(&user.content.text());
        let images: Vec<_> = match &user.content {
            UserContent::Blocks(blocks) => blocks.iter()
                .filter(|b| matches!(b, UserContentBlock::Image(_))).cloned().collect(),
            UserContent::Text(_) => Vec::new(),
        };
        state.last_prompt_content = Some((text.into(), images.into()));
        state.last_prompt_expand_input = false;
    }
    state.recompute_usage_totals(session);
}

impl Drop for InteractiveState {
    fn drop(&mut self) {
        if let Some(tok) = self.discovery_cancel.take() {
            tok.cancel();
        }
        for handle in self.discovery_handles.drain(..) {
            handle.abort();
        }
        self.cancel_active_mcp_reconnect();
        self.abort_turn_tasks();
    }
}

/// Result of evaluating a slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommandOutcome {
    NotACommand,
    Handled,
    Compact(Option<String>),
    StartOAuthLogin(String),
    StartMcpReconnect(Option<String>),
    StartMcpResources,
    StartTreeNavigate { entry_id: String },
    RetryLastPrompt,
    Quit,
}

/// Routing of editor input submitted while an agent turn is already running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusyInput {
    /// Text queued for steering into the running turn.
    Steer(String),
    /// Text queued to run once the current turn finishes.
    FollowUp(String),
}

pub(super) fn strip_follow_up_prefix(input: &str) -> Option<&str> {
    let trimmed = input.trim();
    let prefix = trimmed.get(..10)?;
    if !prefix.eq_ignore_ascii_case("/follow-up") {
        return None;
    }
    let rest = &trimmed[10..];
    if rest.starts_with(char::is_whitespace) {
        let body = rest.trim();
        if !body.is_empty() {
            return Some(body);
        }
    }
    None
}

pub(super) fn peel_follow_up_prefixes(mut input: &str) -> &str {
    while let Some(next) = strip_follow_up_prefix(input) {
        input = next;
    }
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("/follow-up") {
        ""
    } else {
        trimmed
    }
}

/// Routes editor input submitted while an agent turn is running.
///
/// `/follow-up <text>` becomes a follow-up message; anything else is queued as a
/// steering message injected into the running turn.
pub fn route_busy_input(input: &str) -> BusyInput {
    let trimmed = input.trim();
    if strip_follow_up_prefix(trimmed).is_some() {
        let peeled = peel_follow_up_prefixes(trimmed);
        if !peeled.is_empty() {
            return BusyInput::FollowUp(peeled.to_string());
        }
    }
    BusyInput::Steer(trimmed.to_string())
}

