//! Prompt-scoped verification evidence. No file contents or commands are retained.
use crate::harness_policy::CompletionGatePolicy;
use crate::post_edit_check::L1Outcome;
use mehh_agent::types::{AfterToolCallContext, AgentTurnContext, FinishTurnDecision, TurnAction};
use mehh_ai::{AssistantContentBlock, Message, StopReason, UserContent, UserMessage};
use mehh_execpolicy::{classify_verification, is_shell_tool, ShellDialect, VerificationClass};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

const GIT_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HANDOFF_SECTION_BYTES: usize = 4096;
const MAX_HYPOTHESES: usize = 8;

/// Snapshot of workspace-relative dirty code files: path -> `(size, mtime_ms)`.
type GitDirtySnapshot = BTreeMap<String, Option<(u64, u64)>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestRunOutcome {
    Passed,
    Failed,
}

impl TestRunOutcome {
    fn as_label(self) -> &'static str {
        match self {
            Self::Passed => "Passed",
            Self::Failed => "Failed",
        }
    }
}

#[derive(Default)]
pub struct VerificationState {
    dirty: bool,
    nudges_sent: u8,
    pending_nudge: Option<Arc<AtomicBool>>,
    /// Typed outcome of the most recent Level-1 toolchain check batch.
    /// Never inferred from tool output text, and never clears `dirty`.
    pub l1_passed: Option<bool>,
    pub l1_outcome: Option<L1Outcome>,
    pub test_outcome: Option<TestRunOutcome>,
    pub unverified_edits_since_test: bool,
    rejected_hypotheses: Vec<String>,
    git_baseline: Option<GitDirtySnapshot>,
}

pub(crate) fn code_path(path: &str) -> bool {
    let raw = Path::new(path);
    let mut normalized = std::path::PathBuf::new();
    for comp in raw.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return false;
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized
        .components()
        .next()
        .is_some_and(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("docs"))
        })
    {
        return false;
    }
    let file_name_lower = normalized
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    let ext_lower = normalized
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        file_name_lower.as_deref(),
        Some(
            "cargo.lock"
                | "makefile"
                | "dockerfile"
                | "package.json"
                | "tsconfig.json"
                | "go.mod"
                | "go.sum"
        )
    ) || matches!(
        ext_lower.as_deref(),
        Some(
            "rs" | "py"
                | "go"
                | "js"
                | "jsx"
                | "ts"
                | "tsx"
                | "mjs"
                | "cjs"
                | "mts"
                | "cts"
                | "java"
                | "kt"
                | "kts"
                | "swift"
                | "c"
                | "h"
                | "hh"
                | "hpp"
                | "hxx"
                | "cc"
                | "cxx"
                | "cpp"
                | "cs"
                | "rb"
                | "php"
                | "sh"
                | "ps1"
                | "toml"
                | "yaml"
                | "yml"
        )
    )
}

fn has_escaping_parent_dir(p: &Path) -> bool {
    let mut depth: isize = 0;
    for comp in p.components() {
        match comp {
            std::path::Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            std::path::Component::Normal(_) => {
                depth += 1;
            }
            _ => {}
        }
    }
    false
}

fn code_path_in_cwd(path: &str, cwd: Option<&Path>) -> bool {
    let p = Path::new(path);
    if p.is_absolute() {
        if let Some(cwd) = cwd {
            // Strip only Windows verbatim (`\\?\` / `\\?\UNC\`), never the drive letter!
            let normalized = mehh_ai::strip_win_verbatim_path(p);
            let normalized_cwd = mehh_ai::strip_win_verbatim_path(cwd);
            #[cfg(windows)]
            {
                let norm_str = normalized.to_string_lossy().replace('/', "\\");
                let cwd_str = normalized_cwd.to_string_lossy().replace('/', "\\");
                let norm_lower = norm_str.to_ascii_lowercase();
                let cwd_lower = cwd_str.trim_end_matches('\\').to_ascii_lowercase();
                let Some(rest) = norm_lower.strip_prefix(&cwd_lower) else {
                    return false;
                };
                if rest.is_empty() {
                    return false;
                }
                let Some(rel_lower) = rest.strip_prefix('\\') else {
                    return false;
                };
                let rel_orig = &norm_str[norm_str.len() - rel_lower.len()..];
                if has_escaping_parent_dir(Path::new(rel_orig)) {
                    return false;
                }
                return code_path(rel_orig);
            }
            #[cfg(not(windows))]
            {
                return match normalized.strip_prefix(&normalized_cwd) {
                    Ok(rel) => {
                        !has_escaping_parent_dir(rel) && rel.to_str().is_some_and(code_path)
                    }
                    Err(_) => false,
                };
            }
        }
        return false;
    }
    // Reject relative paths that escape above cwd via `..`.
    if has_escaping_parent_dir(p) {
        return false;
    }
    code_path(path)
}

fn file_stat_within_cwd(cwd: &Path, rel: &str) -> Option<(u64, u64)> {
    let rel_path = Path::new(rel);
    if !rel_path
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
    {
        return None;
    }
    // Reject symlink ancestors as well as a symlink leaf: stat-ing through
    // a linked directory would escape cwd even though the leaf is regular.
    let mut current = cwd.to_path_buf();
    let mut meta = None;
    for comp in rel_path.components() {
        if matches!(comp, std::path::Component::CurDir) {
            continue;
        }
        current.push(comp.as_os_str());
        let m = std::fs::symlink_metadata(&current).ok()?;
        if m.file_type().is_symlink() {
            return None;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if (m.file_attributes() & 0x400) != 0 {
                return None;
            }
        }
        meta = Some(m);
    }
    let meta = meta?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Some((meta.len(), mtime_ms))
}

fn parse_porcelain_z_code_paths(stdout: &[u8]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut entries = stdout.split(|&b| b == 0);
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        let is_rename = status[0] == b'R' || status[1] == b'R';
        let is_copy = status[0] == b'C' || status[1] == b'C';
        // For rename/copy (`R`/`C`), porcelain-z emits `XY <new>\0<old>\0`.
        // Keep the origin path for renames so moving a code file into `docs/`
        // is caught; continue discarding the origin path for copies.
        let orig_bytes = if is_rename || is_copy {
            entries.next()
        } else {
            None
        };
        let Ok(rel) = std::str::from_utf8(&entry[3..]) else {
            continue;
        };
        if code_path(rel) {
            paths.push(rel.to_string());
        }
        if is_rename {
            if let Some(orig_bytes) = orig_bytes {
                if let Ok(orig) = std::str::from_utf8(orig_bytes) {
                    if code_path(orig) {
                        paths.push(orig.to_string());
                    }
                }
            }
        }
    }
    paths
}

/// Captures dirty code-file metadata via `git --no-optional-locks status --porcelain -z`
/// with timeout and cancellation. Returns `None` when untrusted, cancelled, timed out, or unavailable.
pub(crate) async fn snapshot_dirty_code_files(
    cwd: &Path,
    trusted: bool,
    cancel: &CancellationToken,
) -> Option<GitDirtySnapshot> {
    if !trusted || cancel.is_cancelled() {
        return None;
    }
    let git = crate::trusted_git(cwd)?;
    let mut cmd = tokio::process::Command::new(&git);
    cmd.args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=all",
    ])
    .current_dir(cwd)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);
    let output = tokio::select! {
        _ = cancel.cancelled() => return None,
        res = tokio::time::timeout(GIT_SNAPSHOT_TIMEOUT, cmd.output()) => res.ok()?.ok()?,
    };
    if !output.status.success() {
        return None;
    }
    // `git status --porcelain -z` always emits paths relative to the git repo
    // root, even when `current_dir` is a subdirectory.
    let mut top_cmd = tokio::process::Command::new(git);
    top_cmd
        .args(["--no-optional-locks", "rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let repo_root = tokio::select! {
        _ = cancel.cancelled() => return None,
        res = tokio::time::timeout(GIT_SNAPSHOT_TIMEOUT, top_cmd.output()) => {
            match res.ok().and_then(|r| r.ok()) {
                Some(out) if out.status.success() => {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if s.is_empty() {
                        return None;
                    }
                    std::path::PathBuf::from(s)
                }
                _ => return None,
            }
        }
    };
    let paths = parse_porcelain_z_code_paths(&output.stdout);
    let cancel_blocking = cancel.clone();
    let map = tokio::task::spawn_blocking(move || {
        let mut map = BTreeMap::new();
        for rel in paths {
            if cancel_blocking.is_cancelled() {
                return None;
            }
            // Track `(size, mtime_ms)` instead of hashing contents to keep the
            // hot post-tool path cheap; same-ms, same-size edits could collide.
            let stat = file_stat_within_cwd(&repo_root, &rel);
            map.insert(rel, stat);
        }
        Some(map)
    })
    .await
    .ok()??;
    Some(map)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    NoEvidence,
    NeedsRetest,
    Failed,
    Passed,
}

impl VerificationState {
    pub fn check_status(&self) -> CheckStatus {
        match self.test_outcome {
            Some(TestRunOutcome::Failed) => CheckStatus::Failed,
            _ if self.unverified_edits_since_test => CheckStatus::NeedsRetest,
            Some(TestRunOutcome::Passed) => CheckStatus::Passed,
            None => CheckStatus::NoEvidence,
        }
    }

    pub(crate) async fn snapshot_for_new_prompt(
        cwd: &Path,
        trusted: bool,
        cancel: &CancellationToken,
    ) -> Self {
        Self {
            git_baseline: snapshot_dirty_code_files(cwd, trusted, cancel).await,
            ..Self::default()
        }
    }

    pub(crate) fn record_l1_outcome(&mut self, passed: Option<bool>) {
        if passed.is_some() {
            self.l1_passed = passed;
        }
    }

    pub fn record_l1_status(&mut self, passed: Option<bool>, outcome: Option<L1Outcome>) {
        self.record_l1_outcome(passed);
        if let Some(status) = outcome {
            self.l1_outcome = Some(status);
        }
    }

    pub fn record_rejected_hypotheses(&mut self, hypotheses: Vec<String>) {
        for raw in hypotheses {
            let Some(clean) = sanitize_handoff_bullet(&raw) else {
                continue;
            };
            if self.rejected_hypotheses.iter().any(|existing| existing == &clean) {
                continue;
            }
            if self.rejected_hypotheses.len() >= MAX_HYPOTHESES {
                self.rejected_hypotheses.remove(0);
            }
            self.rejected_hypotheses.push(clean);
        }
    }

    pub(crate) fn reset_from_prompt_snapshot(&mut self, snap: VerificationState) {
        let preserved_l1 = self.l1_outcome;
        let preserved_test = self.test_outcome;
        let preserved_unverified = self.unverified_edits_since_test;
        let preserved_hypotheses = std::mem::take(&mut self.rejected_hypotheses);
        *self = snap;
        self.l1_outcome = preserved_l1;
        self.test_outcome = preserved_test;
        self.unverified_edits_since_test = preserved_unverified;
        self.rejected_hypotheses = preserved_hypotheses;
    }

    fn mark_unverified_code_edit(&mut self) {
        self.dirty = true;
        self.unverified_edits_since_test = true;
        self.l1_passed = None;
        self.l1_outcome = None;
        self.test_outcome = None;
    }

    pub(crate) fn handoff_sections(&self, last_summary: Option<&str>) -> String {
        let prev_rejected = last_summary
            .and_then(|s| extract_markdown_section(s, "## Rejected Hypotheses"))
            .unwrap_or_default();
        let prev_verify = last_summary
            .and_then(|s| extract_markdown_section(s, "## Verification Status"))
            .unwrap_or_default();

        let mut hypotheses: Vec<String> = Vec::new();
        let mut seen_hypotheses: HashSet<String> = HashSet::new();
        for raw in prev_rejected.into_iter().chain(self.rejected_hypotheses.iter().cloned()) {
            let Some(clean) = sanitize_handoff_bullet(&raw) else {
                continue;
            };
            if is_placeholder_item(&clean) {
                continue;
            }
            if seen_hypotheses.insert(clean.clone()) {
                hypotheses.push(clean);
            }
        }
        if hypotheses.is_empty() {
            hypotheses.push("Unknown".to_string());
        }

        let mut prev_l1: Option<String> = None;
        let mut prev_test: Option<String> = None;
        let mut prev_edits: Option<String> = None;
        let mut extra_verify: Vec<String> = Vec::new();
        let mut seen_extra: HashSet<String> = HashSet::new();
        for raw in prev_verify {
            let Some(clean) = sanitize_handoff_bullet(&raw) else {
                continue;
            };
            if is_placeholder_item(&clean) {
                continue;
            }
            if let Some(val) = clean.strip_prefix("Level 1 toolchain check:") {
                let v = val.trim();
                if !v.is_empty() && !v.eq_ignore_ascii_case("unknown") {
                    prev_l1 = Some(v.to_string());
                }
            } else if let Some(val) = clean.strip_prefix("Direct tests:") {
                let v = val.trim();
                if !v.is_empty() && !v.eq_ignore_ascii_case("unknown") {
                    prev_test = Some(v.to_string());
                }
            } else if let Some(val) = clean.strip_prefix("Unverified code edits:") {
                let v = val.trim();
                if !v.is_empty() && !v.eq_ignore_ascii_case("unknown") {
                    prev_edits = Some(v.to_string());
                }
            } else if seen_extra.insert(clean.clone()) {
                extra_verify.push(clean);
            }
        }

        let has_pending_edits = self.dirty || self.unverified_edits_since_test;
        let l1_label = if let Some(st) = self.l1_outcome {
            st.as_label().to_string()
        } else if !has_pending_edits {
            prev_l1.unwrap_or_else(|| "Unknown".to_string())
        } else {
            "Unknown".to_string()
        };

        let test_label = if let Some(st) = self.test_outcome {
            st.as_label().to_string()
        } else if !has_pending_edits {
            prev_test.unwrap_or_else(|| "Unknown".to_string())
        } else {
            "Unknown".to_string()
        };

        let edits_label = if has_pending_edits {
            "Pending".to_string()
        } else if self.test_outcome == Some(TestRunOutcome::Passed) {
            "None".to_string()
        } else {
            prev_edits.unwrap_or_else(|| "Unknown".to_string())
        };

        let mut verify_items = vec![
            format!("Level 1 toolchain check: {l1_label}"),
            format!("Direct tests: {test_label}"),
            format!("Unverified code edits: {edits_label}"),
        ];
        verify_items.extend(extra_verify);

        let rej_block = format_bounded_section("## Rejected Hypotheses", &hypotheses);
        let ver_block = format_bounded_section("## Verification Status", &verify_items);
        format!("{rej_block}\n\n{ver_block}")
    }

    #[cfg(test)]
    pub(crate) fn set_git_baseline(&mut self, snapshot: Option<GitDirtySnapshot>) {
        self.git_baseline = snapshot;
    }

    pub(crate) fn has_git_baseline(&self) -> bool {
        self.git_baseline.is_some()
    }

    pub(crate) fn apply_git_snapshot_delta(
        &mut self,
        current: GitDirtySnapshot,
        refresh_baseline: bool,
    ) -> bool {
        if refresh_baseline {
            self.git_baseline = Some(current);
            return false;
        }
        if let Some(ref baseline) = self.git_baseline {
            let changed = current
                .iter()
                .any(|(path, stat)| baseline.get(path) != Some(stat))
                || baseline.keys().any(|path| !current.contains_key(path));
            if changed {
                self.mark_unverified_code_edit();
            }
            self.git_baseline = Some(current);
            return changed;
        }
        false
    }

    #[cfg(test)]
    pub(crate) fn observe(&mut self, ctx: &AfterToolCallContext) {
        self.observe_in_cwd(ctx, None);
    }

    pub(crate) fn observe_in_cwd(&mut self, ctx: &AfterToolCallContext, cwd: Option<&Path>) -> bool {
        if incomplete_shell(ctx) { return false; }
        if ctx.is_error || ctx.result.is_error == Some(true) {
            if is_shell_tool(&ctx.tool_call.name) {
                if let Some(command) = ctx.args.get("command").and_then(|c| c.as_str()) {
                    if classify_verification(command, ShellDialect::for_tool(&ctx.tool_call.name))
                        == VerificationClass::DirectVerification
                    {
                        self.test_outcome = Some(TestRunOutcome::Failed);
                    }
                }
            }
            return false;
        }
        let is_code_path = |p: &str| code_path_in_cwd(p, cwd);
        match ctx.tool_call.name.as_str() {
            "write" | "edit" => {
                if ctx
                    .args
                    .get("path")
                    .and_then(|p| p.as_str())
                    .is_some_and(is_code_path)
                {
                    self.mark_unverified_code_edit();
                    return true;
                }
            }
            "undo_edit" => {
                let arg_hit = ctx
                    .args
                    .get("path")
                    .and_then(|p| p.as_str())
                    .is_some_and(is_code_path);
                let details_hit = ctx
                    .result
                    .details
                    .as_ref()
                    .and_then(|d| d["files"].as_array())
                    .is_some_and(|files| files.iter().filter_map(|f| f.as_str()).any(is_code_path));
                if arg_hit || details_hit {
                    self.mark_unverified_code_edit();
                    return true;
                }
            }
            "apply_patch" => {
                if ctx
                    .result
                    .details
                    .as_ref()
                    .and_then(|d| d["files"].as_array())
                    .is_some_and(|files| {
                        files.iter().any(|f| {
                            f["path"].as_str().is_some_and(is_code_path)
                                || f["from"].as_str().is_some_and(is_code_path)
                        })
                    })
                {
                    self.mark_unverified_code_edit();
                    return true;
                }
            }
            name if is_shell_tool(name) => {
                if let Some(command) = ctx.args.get("command").and_then(|c| c.as_str()) {
                    if classify_verification(command, ShellDialect::for_tool(name))
                        == VerificationClass::DirectVerification
                    {
                        self.dirty = false;
                        self.unverified_edits_since_test = false;
                        self.test_outcome = Some(TestRunOutcome::Passed);
                    }
                }
            }
            _ => {}
        }
        false
    }

    pub(crate) fn sync_consumed(&mut self) {
        if let Some(flag) = self.pending_nudge.take() {
            if flag.load(Ordering::Acquire) {
                self.nudges_sent = self.nudges_sent.saturating_add(1);
            }
        }
    }

    pub(crate) fn finish(
        &mut self,
        turn: &AgentTurnContext,
        max_nudges: u8,
    ) -> Option<FinishTurnDecision> {
        self.sync_consumed();
        if !self.dirty
            || self.nudges_sent >= max_nudges
            || turn.assistant_message.stop_reason != StopReason::Stop
            || turn
                .assistant_message
                .content
                .iter()
                .any(|b| matches!(b, AssistantContentBlock::ToolCall(_)))
        {
            return None;
        }
        let consumed = Arc::new(AtomicBool::new(false));
        self.pending_nudge = Some(Arc::clone(&consumed));
        Some(FinishTurnDecision {
            action: TurnAction::Continue,
            inject_message: Some(Message::User(UserMessage {
                content: UserContent::Text(
                    "[harness:verify] Code changed without a confirmed test pass. Run a relevant test if permitted, or explain what remains unverified."
                        .into(),
                ),
                timestamp: mehh_ai::now_ms(),
            })),
            inject_consumed: Some(consumed),
        })
    }
}

pub(crate) fn incomplete_shell(ctx: &AfterToolCallContext) -> bool {
    is_shell_tool(&ctx.tool_call.name)
        && ctx.result.details.as_ref().is_some_and(|d| {
            matches!(d["shellState"].as_str(), Some("background" | "interrupted"))
                || d["cancelled"] == true
        })
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ObserveOutcome {
    pub unattributed_change: bool,
}

pub(crate) async fn observe_after_tool_call(
    state: &std::sync::Mutex<VerificationState>,
    ctx: &AfterToolCallContext,
    cwd: &Path,
    trusted: bool,
    cancel: &CancellationToken,
) -> ObserveOutcome {
    let is_shell = is_shell_tool(&ctx.tool_call.name);
    let is_background = is_shell
        && ctx
            .result
            .details
            .as_ref()
            .is_some_and(|d| d["shellState"].as_str() == Some("background"));
    if is_background {
        return ObserveOutcome::default();
    }
    let is_incomplete = incomplete_shell(ctx);
    let is_direct_edit = !ctx.is_error
        && ctx.result.is_error != Some(true)
        && matches!(
            ctx.tool_call.name.as_str(),
            "write" | "edit" | "apply_patch" | "undo_edit"
        );
    let is_direct_ver = !is_incomplete
        && is_shell
        && ctx
            .args
            .get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|cmd| {
                classify_verification(cmd, ShellDialect::for_tool(&ctx.tool_call.name))
                    == VerificationClass::DirectVerification
            });
    let tool_failed = ctx.is_error || ctx.result.is_error == Some(true);
    let direct_pass = is_direct_ver && !tool_failed;
    let direct_test_failed = is_direct_ver && tool_failed;
    let (need_git_delta, refresh_after_direct_edit) = {
        let mut st = mehh_ai::lock_recover(state);
        let has_baseline = st.has_git_baseline();
        let need_delta = is_shell && has_baseline;
        let marked_code_edit = st.observe_in_cwd(ctx, Some(cwd));
        let need_refresh = is_direct_edit && has_baseline && marked_code_edit;
        (need_delta, need_refresh)
    };
    if refresh_after_direct_edit {
        // Keep `git_baseline` synchronized after direct file-edit tools so a
        // subsequent read-only shell command or `cargo test` does not compare
        // against the stale pre-edit baseline and erase `l1_outcome` / `test_outcome`.
        let snap = snapshot_dirty_code_files(cwd, trusted, cancel).await;
        let mut st = mehh_ai::lock_recover(state);
        if let Some(snap) = snap {
            st.git_baseline = Some(snap);
        } else if !cancel.is_cancelled() {
            st.git_baseline = None;
        }
    }
    let mut unattributed_change = false;
    if need_git_delta {
        let snap = snapshot_dirty_code_files(cwd, trusted, cancel).await;
        let mut st = mehh_ai::lock_recover(state);
        if let Some(snap) = snap {
            let prev_failed = direct_test_failed.then_some(TestRunOutcome::Failed);
            if st.apply_git_snapshot_delta(snap, direct_pass) {
                unattributed_change = true;
            }
            if prev_failed.is_some() {
                st.test_outcome = prev_failed;
            }
        } else if !cancel.is_cancelled() {
            // Fail closed on snapshot failure after a shell command.
            if !direct_pass {
                let prev_failed = direct_test_failed.then_some(TestRunOutcome::Failed);
                st.mark_unverified_code_edit();
                st.git_baseline = None;
                unattributed_change = true;
                if prev_failed.is_some() {
                    st.test_outcome = prev_failed;
                }
            } else {
                // Do not retain a stale pre-edit baseline after a direct pass.
                st.git_baseline = None;
            }
        }
    }
    ObserveOutcome {
        unattributed_change,
    }
}

pub(crate) fn enabled(policy: CompletionGatePolicy, code: bool) -> bool {
    (code || (matches!(option_env!("MEHH_BENCH_VARIANT"), Some("verify" | "bundle"))
        && mehh_tools::bundle_mechanism_selected("verify")))
        && matches!(policy, CompletionGatePolicy::SoftNudge { max_nudges: 1.. })
}

pub fn handoff_sync_enabled() -> bool {
    matches!(option_env!("MEHH_BENCH_VARIANT"), Some("handoff" | "bundle"))
        && mehh_tools::bundle_mechanism_selected("handoff")
}

fn is_placeholder_item(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "" | "unknown" | "(none)" | "none" | "none recorded" | "- unknown" | "n/a"
    )
}

fn sanitize_handoff_bullet(raw: &str) -> Option<String> {
    let stripped = raw
        .trim()
        .trim_start_matches('-')
        .trim_start_matches('*')
        .trim();
    if stripped.is_empty() {
        return None;
    }
    let single_line: String = stripped
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let redacted = mehh_sandbox::redact_secrets(&single_line).0;
    let trimmed = redacted.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut end = trimmed.len().min(320);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let clipped = trimmed[..end].trim();
    (!clipped.is_empty()).then(|| clipped.to_string())
}

fn extract_markdown_section(summary: &str, heading: &str) -> Option<Vec<String>> {
    let mut lines = summary.lines();
    let mut found = false;
    for line in &mut lines {
        if line.trim() == heading {
            found = true;
            break;
        }
    }
    if !found {
        return None;
    }
    let mut items = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.starts_with("## ")
            || trimmed.starts_with("<read-files>")
            || trimmed.starts_with("<modified-files>")
        {
            break;
        }
        if !trimmed.is_empty() {
            items.push(trimmed.to_string());
        }
    }
    Some(items)
}

fn format_bounded_section(heading: &str, items: &[String]) -> String {
    let mut out = heading.to_string();
    for item in items {
        let bullet = format!("\n- {item}");
        if out.len().saturating_add(bullet.len()) <= MAX_HANDOFF_SECTION_BYTES {
            out.push_str(&bullet);
        } else {
            let rem = MAX_HANDOFF_SECTION_BYTES.saturating_sub(out.len());
            if rem > 8 {
                let mut end = rem.min(bullet.len());
                while end > 0 && !bullet.is_char_boundary(end) {
                    end -= 1;
                }
                if end > 3 {
                    out.push_str(&bullet[..end]);
                }
            }
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_gate_porcelain_z_rename_and_copy_keep_destination_path() {
        let raw = b"R  src/new.rs\0docs/old.md\0 C crates/copy.rs\0docs/orig.txt\0 M src/edit.rs\0";
        assert_eq!(
            parse_porcelain_z_code_paths(raw),
            vec![
                "src/new.rs".to_string(),
                "crates/copy.rs".to_string(),
                "src/edit.rs".to_string(),
            ]
        );

        let rename_to_docs = b"R  docs/foo.md\0src/foo.rs\0 C docs/copy.md\0src/orig.rs\0";
        assert_eq!(
            parse_porcelain_z_code_paths(rename_to_docs),
            vec!["src/foo.rs".to_string()]
        );
    }

    #[test]
    fn dc_gate_code_path_only_skips_root_docs_and_honors_max_nudges() {
        assert!(code_path("src/docs/mod.rs"));
        assert!(!code_path("docs/guide.rs"));
        assert!(!code_path("./docs/guide.rs"));
        assert!(code_path("src/new.mts"));
        assert!(code_path("src/new.cts"));
        let cwd = if cfg!(windows) {
            Path::new(r"C:\repo")
        } else {
            Path::new("/repo")
        };
        assert!(!code_path_in_cwd(
            &cwd.join("docs").join("guide.rs").to_string_lossy(),
            Some(cwd),
        ));
        assert!(code_path_in_cwd(
            &cwd.join("src").join("guide.rs").to_string_lossy(),
            Some(cwd),
        ));

        let mut st = VerificationState {
            dirty: true,
            ..Default::default()
        };
        let turn = AgentTurnContext {
            turn_index: 0,
            messages: Arc::new(vec![]),
            assistant_message: mehh_ai::faux_assistant_message("done"),
            tool_results: vec![],
        };
        let d1 = st.finish(&turn, 2).expect("first nudge");
        d1.inject_consumed.unwrap().store(true, Ordering::Release);
        let d2 = st.finish(&turn, 2).expect("second nudge");
        d2.inject_consumed.unwrap().store(true, Ordering::Release);
        assert!(st.finish(&turn, 2).is_none(), "must stop after max_nudges=2");
    }

    #[test]
    fn dc_wave3_code_path_and_stat_guards() {
        // docs/ check is case-insensitive.
        assert!(!code_path("Docs/guide.rs"));
        assert!(!code_path("DOCS/guide.rs"));
        let cwd = if cfg!(windows) {
            Path::new(r"C:\repo")
        } else {
            Path::new("/repo")
        };
        // Absolute paths outside cwd are not workspace code.
        let outside = if cfg!(windows) {
            r"C:\elsewhere\guide.rs".to_string()
        } else {
            "/elsewhere/guide.rs".to_string()
        };
        assert!(
            !code_path_in_cwd(&outside, Some(cwd)),
            "outside-cwd absolute path must fail closed"
        );
        assert!(
            !code_path_in_cwd("../outside.rs", Some(cwd)),
            "relative escape above cwd must fail closed"
        );
        let abs_escape = if cfg!(windows) {
            r"C:\repo\..\outside.rs"
        } else {
            "/repo/../outside.rs"
        };
        assert!(
            !code_path_in_cwd(abs_escape, Some(cwd)),
            "absolute path escaping cwd via `..` must fail closed"
        );
        #[cfg(windows)]
        {
            assert!(
                !code_path_in_cwd(r"D:\repo\src\guide.rs", Some(cwd)),
                "different Windows drive letter must not match C:\\repo"
            );
            let lower_in = r"c:\repo\src\guide.rs";
            assert!(
                code_path_in_cwd(lower_in, Some(cwd)),
                "case-insensitive Windows drive/path inside cwd must resolve"
            );
            let verbatim = format!(r"\\?\{}", cwd.join("src").join("guide.rs").display());
            assert!(
                code_path_in_cwd(&verbatim, Some(cwd)),
                "verbatim-prefix path inside cwd must resolve: {verbatim}"
            );
            let verbatim_docs =
                format!(r"\\?\{}", cwd.join("docs").join("guide.rs").display());
            assert!(!code_path_in_cwd(&verbatim_docs, Some(cwd)));
        }

        // Ancestor symlink components must be rejected, not only the leaf.
        let dir = crate::TempTestDir::new("dc_wave3_stat_symlink");
        let root = dir.path();
        let outside_dir = root.join("outside");
        let inside = root.join("inside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::write(outside_dir.join("evil.rs"), "x").unwrap();
        std::fs::write(inside.join("real.rs"), "x").unwrap();
        assert!(
            file_stat_within_cwd(&inside, "real.rs").is_some(),
            "plain file inside cwd still stats"
        );
        // Creating a directory symlink needs privilege on some Windows
        // setups; fall back to a junction (no privilege needed) and skip
        // only if neither can be created in this environment.
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside_dir, inside.join("link")).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside_dir, inside.join("link"))
            .or_else(|_| {
                std::process::Command::new("cmd")
                    .args(["/c", "mklink", "/J"])
                    .arg("link")
                    .arg(&outside_dir)
                    .current_dir(&inside)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .and_then(|s| {
                        if s.success() {
                            Ok(())
                        } else {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::PermissionDenied,
                                "mklink failed",
                            ))
                        }
                    })
            })
            .is_ok();
        #[cfg(not(any(unix, windows)))]
        let linked = false;
        if linked {
            assert!(
                file_stat_within_cwd(&inside, "link/evil.rs").is_none(),
                "ancestor symlink must be rejected"
            );
        }
    }

    #[test]
    fn dc_gate_undo_edit_last_tx_and_apply_patch_move() {
        let make_ctx = |name: &str, args: serde_json::Value, details: serde_json::Value| {
            let args_map = args.as_object().unwrap().clone();
            AfterToolCallContext {
                assistant_message: mehh_ai::faux_assistant_message(""),
                tool_call: mehh_ai::ToolCall {
                    id: "tc".into(),
                    name: name.into(),
                    arguments: args_map.clone(),
                    arguments_error: None,
                    thought_signature: None,
                },
                args: args_map,
                result: mehh_agent::types::AgentToolResult {
                    content: vec![],
                    details: Some(details),
                    structured_content: None,
                    is_error: Some(false),
                    usage: None,
                    terminate: None,
                },
                is_error: false,
                duration_ms: Some(1),
                context: mehh_agent::AgentContext {
                    messages: Arc::new(vec![]),
                    tools: None,
                },
            }
        };

        let mut st = VerificationState::default();
        st.record_l1_outcome(Some(true));
        st.observe(&make_ctx(
            "undo_edit",
            serde_json::json!({ "scope": "last_tx" }),
            serde_json::json!({ "files": ["src/reverted.rs"] }),
        ));
        assert!(st.dirty && st.l1_passed.is_none());

        let mut st_move = VerificationState::default();
        st_move.observe(&make_ctx(
            "apply_patch",
            serde_json::json!({}),
            serde_json::json!({ "files": [{ "from": "src/old.rs", "path": "docs/notes.md" }] }),
        ));
        assert!(st_move.dirty);
    }

    #[test]
    fn dc_gate_git_snapshot_delta_detects_removed_keys() {
        let mut st = VerificationState::default();
        let mut base = GitDirtySnapshot::new();
        base.insert("src/a.rs".into(), Some((10, 100)));
        st.set_git_baseline(Some(base));
        st.record_l1_outcome(Some(true));

        let empty = GitDirtySnapshot::new();
        st.apply_git_snapshot_delta(empty, false);
        assert!(st.dirty);
        assert!(st.l1_passed.is_none());
        assert_eq!(st.git_baseline, Some(GitDirtySnapshot::new()));
    }

    #[tokio::test]
    async fn dc_gate_observe_after_tool_call_fails_closed_on_snapshot_failure() {
        let make_shell_ctx = |cmd: &str| {
            let args_map = serde_json::json!({ "command": cmd })
                .as_object()
                .unwrap()
                .clone();
            AfterToolCallContext {
                assistant_message: mehh_ai::faux_assistant_message(""),
                tool_call: mehh_ai::ToolCall {
                    id: "tc".into(),
                    name: "bash".into(),
                    arguments: args_map.clone(),
                    arguments_error: None,
                    thought_signature: None,
                },
                args: args_map,
                result: mehh_agent::types::AgentToolResult {
                    content: vec![],
                    details: None,
                    structured_content: None,
                    is_error: Some(false),
                    usage: None,
                    terminate: None,
                },
                is_error: false,
                duration_ms: Some(1),
                context: mehh_agent::AgentContext {
                    messages: Arc::new(vec![]),
                    tools: None,
                },
            }
        };

        let cancel = CancellationToken::new();
        let mut initial = VerificationState::default();
        initial.set_git_baseline(Some(GitDirtySnapshot::new()));
        initial.record_l1_outcome(Some(true));
        let state = std::sync::Mutex::new(initial);
        observe_after_tool_call(
            &state,
            &make_shell_ctx("echo ok"),
            Path::new("."),
            false,
            &cancel,
        )
        .await;
        {
            let st = mehh_ai::lock_recover(&state);
            assert!(st.dirty, "non-direct shell snapshot failure must fail closed");
            assert!(st.l1_passed.is_none());
        }

        let mut pass_initial = VerificationState::default();
        pass_initial.set_git_baseline(Some(GitDirtySnapshot::new()));
        pass_initial.dirty = true;
        let pass_state = std::sync::Mutex::new(pass_initial);
        observe_after_tool_call(
            &pass_state,
            &make_shell_ctx("cargo test"),
            Path::new("."),
            false,
            &cancel,
        )
        .await;
        {
            let st = mehh_ai::lock_recover(&pass_state);
            assert!(!st.dirty);
            assert!(
                !st.has_git_baseline(),
                "direct pass snapshot failure must clear stale baseline"
            );
        }

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let mut cancel_initial = VerificationState::default();
        cancel_initial.set_git_baseline(Some(GitDirtySnapshot::new()));
        cancel_initial.record_l1_outcome(Some(true));
        let cancel_state = std::sync::Mutex::new(cancel_initial);
        observe_after_tool_call(
            &cancel_state,
            &make_shell_ctx("echo ok"),
            Path::new("."),
            false,
            &cancelled,
        )
        .await;
        {
            let st = mehh_ai::lock_recover(&cancel_state);
            assert!(!st.dirty, "cancelled snapshot must not spuriously dirty");
            assert_eq!(st.l1_passed, Some(true));
        }
    }

    #[tokio::test]
    async fn jobs_promote_never_marks_check_passed() {
        let make_shell_ctx = |cmd: &str| {
            let args_map = serde_json::json!({ "command": cmd })
                .as_object()
                .unwrap()
                .clone();
            AfterToolCallContext {
                assistant_message: mehh_ai::faux_assistant_message(""),
                tool_call: mehh_ai::ToolCall {
                    id: "tc".into(),
                    name: "bash".into(),
                    arguments: args_map.clone(),
                    arguments_error: None,
                    thought_signature: None,
                },
                args: args_map,
                result: mehh_agent::types::AgentToolResult {
                    content: vec![],
                    details: None,
                    structured_content: None,
                    is_error: Some(false),
                    usage: None,
                    terminate: None,
                },
                is_error: false,
                duration_ms: Some(1),
                context: mehh_agent::AgentContext {
                    messages: Arc::new(vec![]),
                    tools: None,
                },
            }
        };
        let mut ctx = make_shell_ctx("cargo test");
        ctx.result.details = Some(serde_json::json!({"shellState":"background"}));
        let mut initial = VerificationState::default();
        initial.mark_unverified_code_edit();
        initial.observe(&ctx);
        assert_eq!(initial.check_status(), CheckStatus::NeedsRetest);
        let state = std::sync::Mutex::new(initial);
        observe_after_tool_call(&state, &ctx, Path::new("."), false, &CancellationToken::new()).await;
        assert_eq!(mehh_ai::lock_recover(&state).check_status(), CheckStatus::NeedsRetest);
        ctx.result.details = Some(serde_json::json!({"shellState":"interrupted"}));
        ctx.result.is_error = Some(true);
        observe_after_tool_call(&state, &ctx, Path::new("."), false, &CancellationToken::new()).await;
        assert_eq!(mehh_ai::lock_recover(&state).check_status(), CheckStatus::NeedsRetest);
    }

    #[test]
    fn workflow_verify_fail_edit_pass_edit() {
        use CheckStatus::*;
        let mut state = VerificationState::default();
        state.record_l1_outcome(Some(true));
        assert_eq!(state.check_status(), NoEvidence);
        for _ in 0..2 {
            state.test_outcome = Some(TestRunOutcome::Failed);
            assert_eq!(state.check_status(), Failed);
            state.mark_unverified_code_edit();
            assert_eq!(state.check_status(), NeedsRetest);
        }
        state.test_outcome = Some(TestRunOutcome::Passed);
        state.unverified_edits_since_test = false;
        assert_eq!(state.check_status(), Passed);
        state.mark_unverified_code_edit();
        assert_eq!(state.check_status(), NeedsRetest);
    }

    #[test]
    fn dc_handoff_offline_sections_determinism_typed_outcomes_and_caps() {
        use crate::post_edit_check::L1Outcome;
        use crate::tool_inspection::{SemanticAction, SemanticAntiLoop};

        // 1. Empty state -> deterministic, uses Unknown, distinguishes L1 vs Direct tests.
        let empty = VerificationState::default();
        let first = empty.handoff_sections(None);
        let second = empty.handoff_sections(None);
        assert_eq!(first, second);
        assert!(first.contains("## Rejected Hypotheses"));
        assert!(first.contains("## Verification Status"));
        assert!(first.contains("Level 1 toolchain check: Unknown"));
        assert!(first.contains("Direct tests: Unknown"));
        assert!(first.contains("Unverified code edits: Unknown"));

        // 2. Distinction between Passed / NotFound / Skipped, plus direct test failure after L1 pass,
        //    even when Task 15 completion gate is OFF (`enabled == false` in default builds).
        let mut state = VerificationState::default();
        state.record_l1_status(Some(true), Some(L1Outcome::Passed));
        let args: serde_json::Map<String, serde_json::Value> =
            serde_json::json!({ "command": "cargo test" })
                .as_object()
                .unwrap()
                .clone();
        let failed_shell = AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::faux_tool_call(
                "sh_test",
                "bash",
                serde_json::Value::Object(args.clone()),
            ),
            args,
            result: mehh_agent::AgentToolResult::text("1 failed"),
            is_error: true,
            duration_ms: None,
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        };
        state.observe(&failed_shell);
        let after_test_fail = state.handoff_sections(None);
        assert!(after_test_fail.contains("Level 1 toolchain check: Passed"), "{after_test_fail}");
        assert!(after_test_fail.contains("Direct tests: Failed"), "{after_test_fail}");

        state.record_l1_status(None, Some(L1Outcome::NotFound));
        assert!(state.handoff_sections(None).contains("Level 1 toolchain check: NotFound"));
        state.record_l1_status(None, Some(L1Outcome::Skipped));
        assert!(state.handoff_sections(None).contains("Level 1 toolchain check: Skipped"));

        // 3. Bounded Task 16 failure signals: single shell error does NOT become hypothesis,
        //    repeated failure (warn_at=3) DOES, secrets (including non-sk env/cloud/PEM/Bearer)
        //    are redacted BEFORE signature lowercasing, and repeated counts don't burn multiple slots.
        let mut anti = SemanticAntiLoop::new(24, 3, 5);
        let secret_cases = [
            ("non_sk_env", "DATABASE_PASSWORD=rawsecretvalue99 fail", "rawsecretvalue99"),
            ("aws_key", "error AWS AKIAIOSFODNN7EXAMPLE fail", "AKIAIOSFODNN7EXAMPLE"),
            ("gcp_key", "error GCP AIzaSyDummyGoogleApiKeyValue1234567890 fail", "AIzaSyDummyGoogleApiKeyValue1234567890"),
            ("jwt", "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sigvalue123 fail", "sigvalue123"),
            ("pem", "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAtoken", "MIIEowIBAAKCAQEAtoken"),
            ("bearer", "Authorization: Bearer AbCdEfGhIjKlMnOpQrStUvWxYz", "AbCdEfGhIjKlMnOpQrStUvWxYz"),
        ];
        assert_eq!(
            anti.observe("bash", "single error DATABASE_PASSWORD=singleonly123", true, false),
            SemanticAction::None
        );
        assert!(anti.repeated_failure_hypotheses().is_empty());
        for (_, msg, _) in secret_cases {
            for _ in 0..3 {
                anti.observe("bash", msg, true, false);
            }
        }
        // Extra repetition does not add duplicate hypothesis slot.
        anti.observe("bash", secret_cases[0].1, true, false);
        let hyps = anti.repeated_failure_hypotheses();
        assert_eq!(hyps.len(), secret_cases.len(), "hyps={hyps:?}");
        let joined_hyps = hyps.join("\n");
        assert!(joined_hyps.contains("[redacted:"), "expected redaction markers: {joined_hyps}");
        for (label, _, raw_secret) in secret_cases {
            assert!(
                !joined_hyps.to_ascii_lowercase().contains(&raw_secret.to_ascii_lowercase()),
                "secret {label} leaked in hypothesis: {joined_hyps}"
            );
        }
        state.record_rejected_hypotheses(hyps);

        // 3b. Cross-prompt unverified edit & snapshot failure clear stale Verified/Passed carry-over.
        let edit_ctx = AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::faux_tool_call("e1", "edit", serde_json::json!({ "path": "src/lib.rs" })),
            args: serde_json::json!({ "path": "src/lib.rs" }).as_object().unwrap().clone(),
            result: mehh_agent::AgentToolResult::text("edited"),
            is_error: false,
            duration_ms: None,
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        };
        let mut edit_state = VerificationState::default();
        edit_state.observe(&edit_ctx);
        // Simulate new external prompt before running tests (`dirty` resets, edit marker stays).
        edit_state.reset_from_prompt_snapshot(VerificationState::default());
        let prior_passed = "## Goal\nDone\n\n## Verification Status\n- Level 1 toolchain check: Passed\n- Direct tests: Passed\n- Unverified code edits: None\n";
        let after_cross_prompt = edit_state.handoff_sections(Some(prior_passed));
        assert!(after_cross_prompt.contains("Direct tests: Unknown"), "{after_cross_prompt}");
        assert!(after_cross_prompt.contains("Unverified code edits: Pending"), "{after_cross_prompt}");
        assert!(after_cross_prompt.contains("Level 1 toolchain check: Unknown"), "{after_cross_prompt}");

        let mut fail_snap = VerificationState::default();
        fail_snap.set_git_baseline(Some(GitDirtySnapshot::new()));
        fail_snap.record_l1_status(Some(true), Some(L1Outcome::Passed));
        fail_snap.test_outcome = Some(TestRunOutcome::Passed);
        let snap_mutex = std::sync::Mutex::new(fail_snap);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let non_git_dir = crate::TempTestDir::new("dc_handoff_snap_fail");
        let shell_args: serde_json::Map<String, serde_json::Value> =
            serde_json::json!({ "command": "echo touched" })
                .as_object()
                .unwrap()
                .clone();
        let shell_touched_ctx = AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::faux_tool_call(
                "sh_snap_fail",
                "bash",
                serde_json::Value::Object(shell_args.clone()),
            ),
            args: shell_args,
            result: mehh_agent::AgentToolResult::text("ok"),
            is_error: false,
            duration_ms: None,
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(vec![]),
                tools: None,
            },
        };
        rt.block_on(observe_after_tool_call(
            &snap_mutex,
            &shell_touched_ctx,
            non_git_dir.path(),
            true,
            &CancellationToken::new(),
        ));
        {
            let st = mehh_ai::lock_recover(&snap_mutex);
            assert!(st.dirty);
            assert!(st.unverified_edits_since_test);
            assert!(st.l1_outcome.is_none());
            assert!(st.test_outcome.is_none());
            let snap_sec = st.handoff_sections(None);
            assert!(snap_sec.contains("Unverified code edits: Pending"), "{snap_sec}");
            assert!(snap_sec.contains("Direct tests: Unknown"), "{snap_sec}");
        }

        // 4. Carry over and deduplicate from previous summary, cap <= 4096 bytes per section.
        let giant_item = "H".repeat(500);
        let mut big_hyps = vec![
            state.rejected_hypotheses[0].clone(),
            "tried cached client with stale port".to_string(),
        ];
        for i in 0..20 {
            big_hyps.push(format!("hypothesis-{i}-{giant_item}"));
        }
        state.record_rejected_hypotheses(big_hyps);
        let prev_summary = "## Goal\nFix bug\n\n## Rejected Hypotheses\n- tried cached client with stale port\n- secret=sk-proj-abcdefghijklmnopqrstuvwxyz123456\n\n## Verification Status\n- Level 1 toolchain check: Passed\n- Direct tests: Passed\n";
        let merged = state.handoff_sections(Some(prev_summary));
        assert!(!merged.contains("sk-proj-abcdefghijklmnopqrstuvwxyz123456"));
        let count_dup = merged.matches("tried cached client with stale port").count();
        assert_eq!(count_dup, 1, "must deduplicate carried hypotheses: {merged}");
        let (rej_part, ver_part) = merged
            .split_once("\n\n## Verification Status")
            .expect("both sections present");
        let ver_full = format!("## Verification Status{ver_part}");
        assert!(rej_part.len() <= MAX_HANDOFF_SECTION_BYTES, "rej_len={}", rej_part.len());
        assert!(ver_full.len() <= MAX_HANDOFF_SECTION_BYTES, "ver_len={}", ver_full.len());
    }

    #[tokio::test]
    async fn snapshot_returns_none_outside_git_repo_and_cancel_preserves_baseline() {
        let dir = crate::TempTestDir::new("ver_state_no_git");
        let cancel = CancellationToken::new();
        assert!(
            snapshot_dirty_code_files(dir.path(), true, &cancel).await.is_none(),
            "missing git repo / rev-parse failure must return None rather than falling back to cwd"
        );

        let state = std::sync::Mutex::new(VerificationState {
            git_baseline: Some(BTreeMap::from([(
                "src/lib.rs".to_string(),
                Some((10, 1)),
            )])),
            ..VerificationState::default()
        });
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let ctx = AfterToolCallContext {
            assistant_message: mehh_ai::faux_assistant_message(""),
            tool_call: mehh_ai::faux_tool_call("tc1", "edit", serde_json::json!({"path": "src/lib.rs"})),
            args: serde_json::json!({"path": "src/lib.rs"}).as_object().unwrap().clone(),
            result: mehh_agent::AgentToolResult::text("ok"),
            is_error: false,
            duration_ms: None,
            context: mehh_agent::types::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        };
        observe_after_tool_call(&state, &ctx, dir.path(), true, &cancelled).await;
        assert!(
            mehh_ai::lock_recover(&state).has_git_baseline(),
            "cancelled refresh_after_direct_edit must preserve existing git_baseline"
        );
    }

    #[tokio::test]
    async fn interrupted_shell_checks_git_delta_without_marking_pass_or_fail() {
        let dir = crate::TempTestDir::new("ver_state_interrupted_delta");
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status();
        if !init.is_ok_and(|s| s.success()) {
            return;
        }
        std::fs::write(dir.path().join("tracked.rs"), "fn main() {}\n").unwrap();
        let _ = std::process::Command::new("git")
            .args(["add", "tracked.rs"])
            .current_dir(dir.path())
            .status();
        let _ = std::process::Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "init"])
            .current_dir(dir.path())
            .status();

        let make_shell_ctx = |cmd: &str, details: serde_json::Value, is_error: bool| {
            let args_map = serde_json::json!({ "command": cmd })
                .as_object()
                .unwrap()
                .clone();
            AfterToolCallContext {
                assistant_message: mehh_ai::faux_assistant_message(""),
                tool_call: mehh_ai::ToolCall {
                    id: "sh".into(),
                    name: "bash".into(),
                    arguments: args_map.clone(),
                    arguments_error: None,
                    thought_signature: None,
                },
                args: args_map,
                result: mehh_agent::types::AgentToolResult {
                    content: vec![],
                    details: Some(details),
                    structured_content: None,
                    is_error: Some(is_error),
                    usage: None,
                    terminate: None,
                },
                is_error,
                duration_ms: Some(1),
                context: mehh_agent::AgentContext {
                    messages: Arc::new(vec![]),
                    tools: None,
                },
            }
        };

        let cancel = CancellationToken::new();
        let baseline = snapshot_dirty_code_files(dir.path(), true, &cancel)
            .await
            .expect("git repo snapshot");

        // 1. Background shell still returns early even when a tracked file changed.
        let mut bg_state = VerificationState {
            test_outcome: Some(TestRunOutcome::Passed),
            ..Default::default()
        };
        bg_state.set_git_baseline(Some(baseline.clone()));
        let bg_mutex = std::sync::Mutex::new(bg_state);
        std::fs::write(dir.path().join("tracked.rs"), "fn main() { let x = 1; }\n").unwrap();
        let bg_obs = observe_after_tool_call(
            &bg_mutex,
            &make_shell_ctx("cargo test", serde_json::json!({"shellState": "background"}), false),
            dir.path(),
            true,
            &cancel,
        )
        .await;
        assert!(!bg_obs.unattributed_change);
        assert_eq!(mehh_ai::lock_recover(&bg_mutex).test_outcome, Some(TestRunOutcome::Passed));

        // 2. Interrupted shell with no file change ignores Passed/Failed outcomes.
        let snap_after_edit = snapshot_dirty_code_files(dir.path(), true, &cancel)
            .await
            .expect("git repo snapshot");
        let mut no_delta = VerificationState {
            test_outcome: Some(TestRunOutcome::Passed),
            ..Default::default()
        };
        no_delta.set_git_baseline(Some(snap_after_edit));
        let no_delta_mutex = std::sync::Mutex::new(no_delta);
        let no_delta_obs = observe_after_tool_call(
            &no_delta_mutex,
            &make_shell_ctx("cargo test", serde_json::json!({"shellState": "interrupted"}), true),
            dir.path(),
            true,
            &cancel,
        )
        .await;
        assert!(!no_delta_obs.unattributed_change);
        assert_eq!(mehh_ai::lock_recover(&no_delta_mutex).test_outcome, Some(TestRunOutcome::Passed));

        // 3. Interrupted and cancelled=true shells detect tracked file mutations after a prior pass.
        for details in [
            serde_json::json!({"shellState": "interrupted"}),
            serde_json::json!({"cancelled": true}),
        ] {
            let mut st = VerificationState {
                test_outcome: Some(TestRunOutcome::Passed),
                ..Default::default()
            };
            st.set_git_baseline(Some(baseline.clone()));
            let mutex = std::sync::Mutex::new(st);
            let obs = observe_after_tool_call(
                &mutex,
                &make_shell_ctx("cargo test", details, false),
                dir.path(),
                true,
                &cancel,
            )
            .await;
            assert!(obs.unattributed_change);
            let guard = mehh_ai::lock_recover(&mutex);
            assert_eq!(guard.check_status(), CheckStatus::NeedsRetest);
            assert!(guard.test_outcome.is_none());
        }
    }
}
