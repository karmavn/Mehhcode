//! Prompt-scoped verification evidence. No file contents or commands are retained.
use crate::harness_policy::CompletionGatePolicy;
use mehh_agent::types::{AfterToolCallContext, AgentTurnContext, FinishTurnDecision, TurnAction};
use mehh_ai::{AssistantContentBlock, Message, StopReason, UserContent, UserMessage};
use mehh_execpolicy::{classify_verification, is_shell_tool, ShellDialect, VerificationClass};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

const GIT_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(2);

/// Snapshot of workspace-relative dirty code files: path -> `(size, mtime_ms)`.
type GitDirtySnapshot = BTreeMap<String, Option<(u64, u64)>>;

#[derive(Default)]
pub(crate) struct VerificationState {
    dirty: bool,
    nudges_sent: u8,
    pending_nudge: Option<Arc<AtomicBool>>,
    /// Typed outcome of the most recent Level-1 toolchain check batch.
    /// Never inferred from tool output text, and never clears `dirty`.
    pub(crate) l1_passed: Option<bool>,
    git_baseline: Option<GitDirtySnapshot>,
}

fn code_path(path: &str) -> bool {
    let path = Path::new(path);
    if path
        .components()
        .find(|c| !matches!(c, std::path::Component::CurDir))
        .is_some_and(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("docs"))
        })
    {
        return false;
    }
    matches!(
        path.file_name().and_then(|s| s.to_str()),
        Some(
            "Cargo.lock"
                | "Makefile"
                | "Dockerfile"
                | "package.json"
                | "tsconfig.json"
                | "go.mod"
                | "go.sum"
        )
    ) || matches!(
        path.extension().and_then(|s| s.to_str()),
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
                | "c"
                | "h"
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
    let mut cmd = tokio::process::Command::new("git");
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
    let paths = parse_porcelain_z_code_paths(&output.stdout);
    let cwd_owned = cwd.to_path_buf();
    let map = tokio::task::spawn_blocking(move || {
        let mut map = BTreeMap::new();
        for rel in paths {
            // Track `(size, mtime_ms)` instead of hashing contents to keep the
            // hot post-tool path cheap; same-ms, same-size edits could collide.
            let stat = file_stat_within_cwd(&cwd_owned, &rel);
            map.insert(rel, stat);
        }
        map
    })
    .await
    .ok()?;
    Some(map)
}

impl VerificationState {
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
    ) {
        if refresh_baseline {
            self.git_baseline = Some(current);
            return;
        }
        if let Some(ref baseline) = self.git_baseline {
            let changed = current
                .iter()
                .any(|(path, stat)| baseline.get(path) != Some(stat))
                || baseline.keys().any(|path| !current.contains_key(path));
            if changed {
                self.dirty = true;
                self.l1_passed = None;
            }
            self.git_baseline = Some(current);
        }
    }

    #[cfg(test)]
    pub(crate) fn observe(&mut self, ctx: &AfterToolCallContext) {
        self.observe_in_cwd(ctx, None);
    }

    pub(crate) fn observe_in_cwd(&mut self, ctx: &AfterToolCallContext, cwd: Option<&Path>) {
        if ctx.is_error || ctx.result.is_error == Some(true) {
            return;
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
                    self.dirty = true;
                    self.l1_passed = None;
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
                    self.dirty = true;
                    self.l1_passed = None;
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
                    self.dirty = true;
                    self.l1_passed = None;
                }
            }
            name if is_shell_tool(name) => {
                if let Some(command) = ctx.args.get("command").and_then(|c| c.as_str()) {
                    if classify_verification(command, ShellDialect::for_tool(name))
                        == VerificationClass::DirectVerification
                    {
                        self.dirty = false;
                    }
                }
            }
            _ => {}
        }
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

pub(crate) async fn observe_after_tool_call(
    state: &std::sync::Mutex<VerificationState>,
    ctx: &AfterToolCallContext,
    cwd: &Path,
    trusted: bool,
    cancel: &CancellationToken,
) {
    let is_shell = is_shell_tool(&ctx.tool_call.name);
    let direct_pass = is_shell
        && !ctx.is_error
        && ctx.result.is_error != Some(true)
        && ctx
            .args
            .get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|cmd| {
                classify_verification(cmd, ShellDialect::for_tool(&ctx.tool_call.name))
                    == VerificationClass::DirectVerification
            });
    let need_git_delta = {
        let mut st = mehh_ai::lock_recover(state);
        let need = is_shell && st.has_git_baseline();
        st.observe_in_cwd(ctx, Some(cwd));
        need
    };
    if need_git_delta {
        let snap = snapshot_dirty_code_files(cwd, trusted, cancel).await;
        let mut st = mehh_ai::lock_recover(state);
        if let Some(snap) = snap {
            st.apply_git_snapshot_delta(snap, direct_pass);
        } else if !cancel.is_cancelled() {
            // Fail closed on snapshot failure after a shell command.
            if !direct_pass {
                st.dirty = true;
                st.l1_passed = None;
            } else {
                // Do not retain a stale pre-edit baseline after a direct pass.
                st.git_baseline = None;
            }
        }
    }
}

pub(crate) fn enabled(policy: CompletionGatePolicy) -> bool {
    matches!(option_env!("MEHH_BENCH_VARIANT"), Some("verify" | "bundle"))
        && matches!(policy, CompletionGatePolicy::SoftNudge { max_nudges: 1.. })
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

        let mut st = VerificationState::default();
        st.dirty = true;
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
}
