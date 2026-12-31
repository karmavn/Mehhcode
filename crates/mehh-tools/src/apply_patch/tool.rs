use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_ai::{sha256_bytes, TextContent, ToolResultContentBlock};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{apply_update_chunks, extract_patch_input, parse_patch, ChunkLineOp, PatchHunk, UpdateChunk};
use crate::core::context::{self, PathPolicy};
use crate::core::fs::{
    atomic_case_rename_with_bytes, atomic_write_checked, atomic_write_checked_with_permissions,
    create_parent_dirs_with_rollback, parse_inspected_targets, read_file_bounded,
    remove_file_clearing_readonly_checked, resolve_write_target_checked, run_rollback,
    targets_match, RollbackStep, MAX_DIFF_INPUT_BYTES,
};
use crate::core::output::truncate_head;
use crate::file_mutation_queue::{get_mutation_queue_key, with_file_mutation_queue_keys};
use crate::undo_edit::{
    EditUndoStore, UndoOp, MAX_SNAPSHOT_BYTES, MAX_TOTAL_UNDO_BYTES, UNDO_UNAVAILABLE_WARNING,
};

const MAX_PATCH_FILE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_DIFF_BYTES: usize = 64 * 1024;

const APPLY_PATCH_DESCRIPTION: &str = concat!(
    "Apply a multi-file patch atomically using the '*** Begin Patch' envelope grammar. ",
    "Prefer apply_patch for coordinated multi-file edits after reading target lines, and ",
    "never use standard unified diff '--- a/' / '+++ b/' file headers.\n\n",
    "Supported headers inside '*** Begin Patch' ... '*** End Patch':\n",
    "- *** Add File: <path>    (every content line prefixed with '+')\n",
    "- *** Delete File: <path>\n",
    "- *** Update File: <path> (optional '*** Move to: <new_path>' immediately after, followed by one or more '@@ [context]' hunks; lines use ' ' keep, '-' remove, '+' add, optional trailing '*** End of File')\n\n",
    "Example:\n",
    "*** Begin Patch\n",
    "*** Add File: src/new.rs\n",
    "+pub fn hi() {}\n",
    "*** Update File: src/lib.rs\n",
    "*** Move to: src/Lib.rs\n",
    "@@ pub fn run()\n",
    "-    old();\n",
    "+    new();\n",
    "*** Delete File: src/obsolete.rs\n",
    "*** End Patch",
);

#[derive(Debug, Clone)]
pub struct ApplyPatchTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub undo_store: Option<Arc<EditUndoStore>>,
    pub sandbox_config: Option<crate::SharedSandboxConfig>,
}

impl ApplyPatchTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            path_policy: PathPolicy::Unrestricted,
            undo_store: None,
            sandbox_config: None,
        }
    }

    pub fn with_path_policy(mut self, policy: PathPolicy) -> Self {
        self.path_policy = policy;
        self
    }

    pub fn with_undo_store(mut self, undo_store: Arc<EditUndoStore>) -> Self {
        self.undo_store = Some(undo_store);
        self
    }

    pub fn with_sandbox_config(mut self, sandbox_config: crate::SharedSandboxConfig) -> Self {
        self.sandbox_config = Some(sandbox_config);
        self
    }
}

enum ResolvedHunk {
    Add {
        raw_path: String,
        full_path: PathBuf,
        contents: String,
    },
    Delete {
        raw_path: String,
        full_path: PathBuf,
    },
    Update {
        raw_path: String,
        full_path: PathBuf,
        chunks: Vec<super::UpdateChunk>,
    },
    Move {
        raw_from: String,
        raw_to: String,
        full_from: PathBuf,
        full_to: PathBuf,
        chunks: Vec<super::UpdateChunk>,
    },
}

enum DeleteBytes {
    Present(Arc<[u8]>),
    PresentOversized,
}

enum PreparedHunk {
    Add {
        queue_key: String,
        full_path: PathBuf,
        expected_target: PathBuf,
        new_bytes: Arc<[u8]>,
        post_hash: [u8; 32],
    },
    Delete {
        raw_path: String,
        queue_key: String,
        full_path: PathBuf,
        expected_target: PathBuf,
        orig_bytes: DeleteBytes,
        orig_permissions: std::fs::Permissions,
    },
    Update {
        queue_key: String,
        full_path: PathBuf,
        expected_target: PathBuf,
        orig_permissions: std::fs::Permissions,
        orig_bytes: Arc<[u8]>,
        new_bytes: Arc<[u8]>,
        post_hash: [u8; 32],
    },
    Move {
        raw_from: String,
        from_key: String,
        to_key: String,
        full_from: PathBuf,
        full_to: PathBuf,
        expected_from: PathBuf,
        expected_to: PathBuf,
        is_case_only: bool,
        from_permissions: std::fs::Permissions,
        orig_bytes: Arc<[u8]>,
        new_bytes: Arc<[u8]>,
        post_hash: [u8; 32],
    },
}

struct DiffInput {
    kind: &'static str,
    header_old: String,
    header_new: String,
    orig: Option<Arc<[u8]>>,
    new: Option<Arc<[u8]>>,
    oversized: bool,
}

fn validate_inspected_path(
    inspected_targets: Option<&HashMap<String, PathBuf>>,
    raw_path: &str,
    current_target: &Path,
) -> Result<PathBuf, String> {
    let Some(approved_map) = inspected_targets else {
        return Ok(context::canonicalize_lossy(current_target));
    };
    let approved = approved_map.get(raw_path).ok_or_else(|| {
        format!("Refusing to patch '{raw_path}': missing from inspected approval set")
    })?;
    if !targets_match(current_target, approved) {
        return Err(format!(
            "Refusing to patch '{raw_path}': target changed since it was inspected"
        ));
    }
    Ok(approved.clone())
}

fn ensure_locked_key(
    locked_keys: &HashSet<String>,
    key: &str,
    raw_path: &str,
) -> Result<(), String> {
    if !locked_keys.contains(key) {
        return Err(format!(
            "Refusing to patch '{raw_path}': target changed while acquiring lock"
        ));
    }
    Ok(())
}

fn insert_unique_key(seen: &mut HashSet<String>, key: &str, raw_path: &str) -> Result<(), String> {
    if !seen.insert(key.to_string()) {
        return Err(format!(
            "Conflicting patch operations resolve to the same file target for '{raw_path}'"
        ));
    }
    Ok(())
}

async fn read_regular_file_checked(
    path: &Path,
    display_label: &str,
    follow_symlinks: bool,
) -> Result<(Arc<[u8]>, std::fs::Metadata), String> {
    let meta = if follow_symlinks {
        tokio::fs::metadata(path).await
    } else {
        tokio::fs::symlink_metadata(path).await
    }
    .map_err(|e| format!("Failed to stat '{display_label}': {e}"))?;

    if !meta.file_type().is_file() {
        return Err(format!(
            "Refusing to patch '{display_label}': target must be a regular file"
        ));
    }
    if meta.len() > MAX_PATCH_FILE_BYTES {
        return Err(format!(
            "File '{display_label}' is too large to patch (exceeds {MAX_PATCH_FILE_BYTES} byte limit)"
        ));
    }
    match read_file_bounded(path, MAX_PATCH_FILE_BYTES).await {
        Ok(Some(bytes)) => Ok((Arc::from(bytes), meta)),
        Ok(None) => Err(format!(
            "File '{display_label}' is too large to patch (exceeds {MAX_PATCH_FILE_BYTES} byte limit)"
        )),
        Err(e) => Err(format!("Failed to read '{display_label}': {e}")),
    }
}

async fn ensure_absent_for_create(path: &Path, display_label: &str) -> Result<(), String> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Err(format!(
            "Refusing to overwrite existing path '{display_label}'"
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed to stat '{display_label}': {e}")),
    }
}

fn chunks_look_like_echoed_anchors(chunks: &[UpdateChunk], original_file: &str) -> bool {
    let mut hunk_lines = String::new();
    for chunk in chunks {
        for op in &chunk.ops {
            let line = match op {
                ChunkLineOp::Add(s) | ChunkLineOp::Remove(s) => s.as_str(),
                ChunkLineOp::Keep(_) => continue,
            };
            if !hunk_lines.is_empty() {
                hunk_lines.push('\n');
            }
            hunk_lines.push_str(line);
        }
    }
    crate::core::text::looks_like_echoed_anchors(&hunk_lines, original_file)
}

async fn prepare_patch_hunks(
    resolved: Vec<ResolvedHunk>,
    locked_keys: &HashSet<String>,
    path_policy: &PathPolicy,
    inspected_targets: Option<&HashMap<String, PathBuf>>,
    record_undo: bool,
    cancel: &CancellationToken,
) -> Result<(Vec<PreparedHunk>, Vec<String>, bool), String> {
    let mut seen_keys = HashSet::with_capacity(resolved.len());
    let mut touched_keys = Vec::with_capacity(resolved.len());
    let mut prepared = Vec::with_capacity(resolved.len());
    let mut undo_unavailable = false;

    for hunk in resolved {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }
        match hunk {
            ResolvedHunk::Add {
                raw_path,
                full_path,
                contents,
            } => {
                let current_target = resolve_write_target_checked(&full_path).await?;
                path_policy.validate(&current_target)?;
                if crate::core::text::looks_like_echoed_anchors(&contents, "") {
                    return Err(format!(
                        "Add File hunk for '{raw_path}' appears to contain echoed ReadTool line-hash prefixes (`N#xx|...`). Strip `N#xx|` prefixes before adding the file."
                    ));
                }
                let expected_target =
                    validate_inspected_path(inspected_targets, &raw_path, &current_target)?;
                ensure_absent_for_create(&full_path, &raw_path).await?;
                let queue_key = get_mutation_queue_key(&current_target);
                ensure_locked_key(locked_keys, &queue_key, &raw_path)?;
                insert_unique_key(&mut seen_keys, &queue_key, &raw_path)?;
                touched_keys.push(queue_key.clone());
                let new_bytes: Arc<[u8]> = Arc::from(contents.into_bytes());
                let post_hash = sha256_bytes(&new_bytes);
                prepared.push(PreparedHunk::Add {
                    queue_key,
                    full_path,
                    expected_target,
                    new_bytes,
                    post_hash,
                });
            }
            ResolvedHunk::Delete {
                raw_path,
                full_path,
            } => {
                let current_target = resolve_write_target_checked(&full_path).await?;
                path_policy.validate(&current_target)?;
                let expected_target =
                    validate_inspected_path(inspected_targets, &raw_path, &current_target)?;
                let meta = tokio::fs::symlink_metadata(&full_path)
                    .await
                    .map_err(|e| format!("Failed to stat '{raw_path}': {e}"))?;
                if !meta.file_type().is_file() {
                    return Err(format!(
                        "Refusing to delete '{raw_path}': target must be a regular file (not a directory or symlink)"
                    ));
                }
                if meta.len() > MAX_PATCH_FILE_BYTES {
                    return Err(format!(
                        "File '{raw_path}' is too large to delete via patch (exceeds {MAX_PATCH_FILE_BYTES} byte limit)"
                    ));
                }
                let queue_key = get_mutation_queue_key(&current_target);
                ensure_locked_key(locked_keys, &queue_key, &raw_path)?;
                insert_unique_key(&mut seen_keys, &queue_key, &raw_path)?;
                touched_keys.push(queue_key.clone());
                let orig_bytes = match read_file_bounded(&full_path, MAX_TOTAL_UNDO_BYTES as u64)
                    .await
                    .map_err(|e| format!("Failed to read '{raw_path}': {e}"))?
                {
                    Some(bytes) => {
                        if record_undo && bytes.len() > MAX_SNAPSHOT_BYTES {
                            undo_unavailable = true;
                        }
                        DeleteBytes::Present(Arc::from(bytes))
                    }
                    None => {
                        if record_undo {
                            undo_unavailable = true;
                        }
                        DeleteBytes::PresentOversized
                    }
                };
                prepared.push(PreparedHunk::Delete {
                    raw_path,
                    queue_key,
                    full_path,
                    expected_target,
                    orig_bytes,
                    orig_permissions: meta.permissions(),
                });
            }
            ResolvedHunk::Update {
                raw_path,
                full_path,
                chunks,
            } => {
                let current_target = resolve_write_target_checked(&full_path).await?;
                path_policy.validate(&current_target)?;
                let queue_key = get_mutation_queue_key(&current_target);
                ensure_locked_key(locked_keys, &queue_key, &raw_path)?;
                let expected_target =
                    validate_inspected_path(inspected_targets, &raw_path, &current_target)?;
                insert_unique_key(&mut seen_keys, &queue_key, &raw_path)?;
                touched_keys.push(queue_key.clone());

                let (orig_bytes, orig_meta) =
                    read_regular_file_checked(&current_target, &raw_path, true).await?;
                if record_undo && orig_bytes.len() > MAX_SNAPSHOT_BYTES {
                    undo_unavailable = true;
                }
                let orig_text = std::str::from_utf8(&orig_bytes)
                    .map_err(|e| format!("File '{raw_path}' is not valid UTF-8: {e}"))?;
                if chunks_look_like_echoed_anchors(&chunks, orig_text) {
                    return Err(format!(
                        "Update File hunk for '{raw_path}' appears to contain echoed ReadTool line-hash prefixes (`N#xx|...`). Strip `N#xx|` prefixes from patch lines."
                    ));
                }
                let new_text = apply_update_chunks(orig_text, &raw_path, &chunks)?;
                if new_text == orig_text {
                    return Err(format!(
                        "No changes made to '{raw_path}'. Patch produced identical content."
                    ));
                }
                let new_bytes: Arc<[u8]> = Arc::from(new_text.into_bytes());
                let post_hash = sha256_bytes(&new_bytes);
                prepared.push(PreparedHunk::Update {
                    queue_key,
                    full_path,
                    expected_target,
                    orig_permissions: orig_meta.permissions(),
                    orig_bytes,
                    new_bytes,
                    post_hash,
                });
            }
            ResolvedHunk::Move {
                raw_from,
                raw_to,
                full_from,
                full_to,
                chunks,
            } => {
                let current_from = resolve_write_target_checked(&full_from).await?;
                let current_to = resolve_write_target_checked(&full_to).await?;
                path_policy.validate(&current_from)?;
                path_policy.validate(&current_to)?;
                let expected_from =
                    validate_inspected_path(inspected_targets, &raw_from, &current_from)?;
                let expected_to =
                    validate_inspected_path(inspected_targets, &raw_to, &current_to)?;

                let from_key = get_mutation_queue_key(&current_from);
                let to_key = get_mutation_queue_key(&current_to);
                let is_case_only = from_key == to_key;
                ensure_locked_key(locked_keys, &from_key, &raw_from)?;

                let (orig_bytes, from_meta) =
                    read_regular_file_checked(&full_from, &raw_from, false).await?;

                if is_case_only {
                    ensure_locked_key(locked_keys, &to_key, &raw_to)?;
                    if full_from.file_name() == full_to.file_name()
                        || !targets_match(&full_from, &full_to)
                    {
                        return Err(format!(
                            "Conflicting move '{raw_from}' -> '{raw_to}': invalid case-only target"
                        ));
                    }
                    insert_unique_key(&mut seen_keys, &from_key, &raw_from)?;
                    touched_keys.push(from_key.clone());

                    match tokio::fs::symlink_metadata(&full_to).await {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("Failed to stat '{raw_to}': {e}")),
                        Ok(to_meta) => {
                            if !to_meta.file_type().is_file() {
                                return Err(format!(
                                    "Refusing to rename '{raw_from}' -> '{raw_to}': target must be a regular file"
                                ));
                            }
                            let same_file = {
                                #[cfg(unix)]
                                {
                                    use std::os::unix::fs::MetadataExt;
                                    from_meta.dev() == to_meta.dev()
                                        && from_meta.ino() == to_meta.ino()
                                }
                                #[cfg(windows)]
                                {
                                    matches!(
                                        (
                                            tokio::fs::canonicalize(&full_from).await,
                                            tokio::fs::canonicalize(&full_to).await
                                        ),
                                        (Ok(cf), Ok(ct)) if cf == ct
                                    )
                                }
                                #[cfg(not(any(unix, windows)))]
                                {
                                    false
                                }
                            };
                            if !same_file {
                                return Err(format!(
                                    "Refusing to overwrite existing path '{raw_to}'"
                                ));
                            }
                        }
                    }
                } else {
                    ensure_absent_for_create(&full_to, &raw_to).await?;
                    ensure_locked_key(locked_keys, &to_key, &raw_to)?;
                    insert_unique_key(&mut seen_keys, &from_key, &raw_from)?;
                    insert_unique_key(&mut seen_keys, &to_key, &raw_to)?;
                    touched_keys.push(from_key.clone());
                    touched_keys.push(to_key.clone());
                }

                if record_undo && orig_bytes.len() > MAX_SNAPSHOT_BYTES {
                    undo_unavailable = true;
                }
                let new_bytes: Arc<[u8]> = if chunks.is_empty() {
                    Arc::clone(&orig_bytes)
                } else {
                    let orig_text = std::str::from_utf8(&orig_bytes)
                        .map_err(|e| format!("File '{raw_from}' is not valid UTF-8: {e}"))?;
                    if chunks_look_like_echoed_anchors(&chunks, orig_text) {
                        return Err(format!(
                            "Update/Move hunk for '{raw_from}' appears to contain echoed ReadTool line-hash prefixes (`N#xx|...`). Strip `N#xx|` prefixes from patch lines."
                        ));
                    }
                    Arc::from(apply_update_chunks(orig_text, &raw_from, &chunks)?.into_bytes())
                };
                let post_hash = sha256_bytes(&new_bytes);
                prepared.push(PreparedHunk::Move {
                    raw_from,
                    from_key,
                    to_key,
                    full_from,
                    full_to,
                    expected_from,
                    expected_to,
                    is_case_only,
                    from_permissions: from_meta.permissions(),
                    orig_bytes,
                    new_bytes,
                    post_hash,
                });
            }
        }
    }

    Ok((prepared, touched_keys, undo_unavailable))
}

async fn remove_regular_file_checked(
    full_path: &Path,
    expected_target: &Path,
    raw_label: &str,
) -> Result<(), String> {
    let meta = tokio::fs::symlink_metadata(full_path)
        .await
        .map_err(|e| format!("Failed to stat '{raw_label}' before delete: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "Refusing to delete '{raw_label}': target is no longer a regular file"
        ));
    }
    let current = resolve_write_target_checked(full_path).await?;
    if !targets_match(&current, expected_target) {
        return Err(format!(
            "Refusing to delete '{raw_label}': target changed before delete"
        ));
    }
    remove_file_clearing_readonly_checked(full_path)
        .await
        .map_err(|e| format!("Failed to delete '{raw_label}': {e}"))
}

#[derive(Debug)]
struct Phase2Error {
    message: String,
    rollback_failed: bool,
}

async fn execute_patch_phase2(prepared: &[PreparedHunk]) -> Result<(), Phase2Error> {
    let mut rollback_log = Vec::new();

    let res: Result<(), String> = async {
        // Phase 2a + 2b: parent dir creation and all file writes before any case renames or deletes.
        for item in prepared {
            match item {
                PreparedHunk::Add {
                    full_path,
                    expected_target,
                    new_bytes,
                    ..
                } => {
                    create_parent_dirs_with_rollback(full_path, &mut rollback_log).await?;
                    atomic_write_checked(full_path, expected_target, new_bytes).await?;
                    rollback_log.push(RollbackStep::RemoveCreatedFile {
                        req: full_path.clone(),
                        expected_target: expected_target.clone(),
                    });
                }
                PreparedHunk::Update {
                    full_path,
                    expected_target,
                    orig_permissions,
                    orig_bytes,
                    new_bytes,
                    ..
                } => {
                    atomic_write_checked(full_path, expected_target, new_bytes).await?;
                    rollback_log.push(RollbackStep::RestoreFile {
                        req: full_path.clone(),
                        expected_target: expected_target.clone(),
                        bytes: Arc::clone(orig_bytes),
                        permissions: Some(orig_permissions.clone()),
                    });
                }
                PreparedHunk::Move {
                    full_to,
                    expected_to,
                    from_permissions,
                    new_bytes,
                    is_case_only: false,
                    ..
                } => {
                    create_parent_dirs_with_rollback(full_to, &mut rollback_log).await?;
                    atomic_write_checked_with_permissions(
                        full_to,
                        expected_to,
                        new_bytes,
                        Some(from_permissions.clone()),
                    )
                    .await?;
                    rollback_log.push(RollbackStep::RemoveCreatedFile {
                        req: full_to.clone(),
                        expected_target: expected_to.clone(),
                    });
                }
                PreparedHunk::Delete { .. }
                | PreparedHunk::Move {
                    is_case_only: true, ..
                } => {}
            }
        }

        // Phase 2c (step 1): case-only renames only after all new-file writes succeed.
        for item in prepared {
            if let PreparedHunk::Move {
                full_from,
                full_to,
                expected_from,
                expected_to,
                is_case_only: true,
                orig_bytes,
                new_bytes,
                ..
            } = item
            {
                atomic_case_rename_with_bytes(
                    full_from,
                    expected_from,
                    full_to,
                    expected_to,
                    new_bytes,
                )
                .await?;
                rollback_log.push(RollbackStep::CaseRenameBack {
                    from_req: full_to.clone(),
                    from_expected: expected_to.clone(),
                    to_req: full_from.clone(),
                    to_expected: expected_from.clone(),
                    bytes: Arc::clone(orig_bytes),
                });
            }
        }

        // Phase 2c (step 2a): restorable deletions and cross-path move source removals first.
        for item in prepared {
            match item {
                PreparedHunk::Delete {
                    raw_path,
                    full_path,
                    expected_target,
                    orig_bytes: DeleteBytes::Present(bytes),
                    orig_permissions,
                    ..
                } => {
                    remove_regular_file_checked(full_path, expected_target, raw_path).await?;
                    rollback_log.push(RollbackStep::RestoreFile {
                        req: full_path.clone(),
                        expected_target: expected_target.clone(),
                        bytes: Arc::clone(bytes),
                        permissions: Some(orig_permissions.clone()),
                    });
                }
                PreparedHunk::Move {
                    raw_from,
                    full_from,
                    expected_from,
                    is_case_only: false,
                    from_permissions,
                    orig_bytes,
                    ..
                } => {
                    remove_regular_file_checked(full_from, expected_from, raw_from).await?;
                    rollback_log.push(RollbackStep::RestoreFile {
                        req: full_from.clone(),
                        expected_target: expected_from.clone(),
                        bytes: Arc::clone(orig_bytes),
                        permissions: Some(from_permissions.clone()),
                    });
                }
                PreparedHunk::Add { .. }
                | PreparedHunk::Update { .. }
                | PreparedHunk::Delete {
                    orig_bytes: DeleteBytes::PresentOversized,
                    ..
                }
                | PreparedHunk::Move {
                    is_case_only: true, ..
                } => {}
            }
        }

        // Phase 2c (step 2b): unrestorable oversized deletions only after all restorable steps succeed.
        for item in prepared {
            if let PreparedHunk::Delete {
                raw_path,
                full_path,
                expected_target,
                orig_bytes: DeleteBytes::PresentOversized,
                ..
            } = item
            {
                remove_regular_file_checked(full_path, expected_target, raw_path).await?;
                rollback_log.push(RollbackStep::UnrestorableOversized(full_path.clone()));
            }
        }

        Ok(())
    }
    .await;

    if let Err(err) = res {
        if let Some(rb_err) = run_rollback(rollback_log).await {
            return Err(Phase2Error {
                message: format!("{err}; rollback also failed: {rb_err}"),
                rollback_failed: true,
            });
        }
        return Err(Phase2Error {
            message: err,
            rollback_failed: false,
        });
    }
    Ok(())
}

async fn execute_patch_phase2_with_undo_guard(
    prepared: &[PreparedHunk],
    undo_store: Option<&crate::EditUndoStore>,
    touched_keys: &[String],
) -> Result<(), String> {
    if let Err(err) = execute_patch_phase2(prepared).await {
        if err.rollback_failed {
            if let Some(store) = undo_store {
                for key in touched_keys {
                    store.invalidate_file_with_key(key);
                }
            }
        }
        return Err(err.message);
    }
    Ok(())
}

async fn build_patch_diff(inputs: Vec<DiffInput>) -> Result<String, tokio::task::JoinError> {
    tokio::task::spawn_blocking(move || {
        let mut chunks = Vec::with_capacity(inputs.len());
        for item in inputs {
            if item.oversized {
                chunks.push(format!(
                    "--- {}\n+++ {}\n(file exceeded diff size limit)",
                    item.header_old, item.header_new
                ));
                continue;
            }
            let before_str = item
                .orig
                .as_deref()
                .map_or(Some(""), |b| std::str::from_utf8(b).ok());
            let after_str = item
                .new
                .as_deref()
                .map_or(Some(""), |b| std::str::from_utf8(b).ok());
            match (before_str, after_str) {
                (Some(before), Some(after)) => {
                    let rendered = similar::TextDiff::from_lines(before, after)
                        .unified_diff()
                        .context_radius(3)
                        .header(&item.header_old, &item.header_new)
                        .to_string();
                    if !rendered.is_empty() {
                        chunks.push(rendered);
                    }
                }
                _ => {
                    chunks.push(format!(
                        "{} {} -> {} (binary content)",
                        item.kind, item.header_old, item.header_new
                    ));
                }
            }
        }
        let combined = chunks.join("\n");
        truncate_head(&combined, MAX_DIFF_BYTES, "\n... [diff truncated]")
    })
    .await
}

fn collect_outputs_and_undo_ops(
    cwd: &Path,
    prepared: Vec<PreparedHunk>,
    record_undo: bool,
    undo_unavailable: &mut bool,
) -> (
    Vec<String>,
    Vec<serde_json::Value>,
    Vec<UndoOp>,
    Vec<DiffInput>,
) {
    let mut summary_lines = Vec::with_capacity(prepared.len());
    let mut files_json = Vec::with_capacity(prepared.len());
    let mut undo_ops = Vec::with_capacity(prepared.len());
    let mut diff_inputs = Vec::with_capacity(prepared.len());

    for item in prepared {
        match item {
            PreparedHunk::Add {
                queue_key,
                full_path,
                expected_target,
                new_bytes,
                post_hash,
            } => {
                let disp = context::display_relative_path(&full_path, cwd);
                summary_lines.push(format!("A {disp}"));
                files_json.push(json!({ "op": "add", "path": disp }));
                let oversized = new_bytes.len() > MAX_DIFF_INPUT_BYTES;
                if record_undo && !*undo_unavailable {
                    undo_ops.push(UndoOp::DeleteCreated {
                        queue_key,
                        path: full_path,
                        target: expected_target,
                        post_hash,
                    });
                }
                diff_inputs.push(DiffInput {
                    kind: "A",
                    header_old: disp.clone(),
                    header_new: disp,
                    orig: None,
                    new: (!oversized).then_some(new_bytes),
                    oversized,
                });
            }
            PreparedHunk::Delete {
                queue_key,
                full_path,
                expected_target,
                orig_bytes,
                orig_permissions,
                ..
            } => {
                let disp = context::display_relative_path(&full_path, cwd);
                summary_lines.push(format!("D {disp}"));
                files_json.push(json!({ "op": "delete", "path": disp }));
                match orig_bytes {
                    DeleteBytes::Present(bytes) => {
                        if record_undo && !*undo_unavailable && bytes.len() <= MAX_SNAPSHOT_BYTES {
                            undo_ops.push(UndoOp::RestoreExisted {
                                queue_key,
                                path: full_path,
                                target: expected_target,
                                pre_bytes: Arc::clone(&bytes),
                                expected_post_hash: None,
                                permissions: Some(orig_permissions),
                            });
                        } else if record_undo {
                            *undo_unavailable = true;
                        }
                        let oversized = bytes.len() > MAX_DIFF_INPUT_BYTES;
                        diff_inputs.push(DiffInput {
                            kind: "D",
                            header_old: disp.clone(),
                            header_new: disp,
                            orig: (!oversized).then_some(bytes),
                            new: None,
                            oversized,
                        });
                    }
                    DeleteBytes::PresentOversized => {
                        if record_undo {
                            *undo_unavailable = true;
                        }
                        diff_inputs.push(DiffInput {
                            kind: "D",
                            header_old: disp.clone(),
                            header_new: disp,
                            orig: None,
                            new: None,
                            oversized: true,
                        });
                    }
                }
            }
            PreparedHunk::Update {
                queue_key,
                full_path,
                expected_target,
                orig_permissions,
                orig_bytes,
                new_bytes,
                post_hash,
            } => {
                let disp = context::display_relative_path(&full_path, cwd);
                summary_lines.push(format!("M {disp}"));
                files_json.push(json!({ "op": "update", "path": disp }));
                let oversized = orig_bytes.len() > MAX_DIFF_INPUT_BYTES
                    || new_bytes.len() > MAX_DIFF_INPUT_BYTES;
                if record_undo && !*undo_unavailable && orig_bytes.len() <= MAX_SNAPSHOT_BYTES {
                    undo_ops.push(UndoOp::RestoreExisted {
                        queue_key,
                        path: full_path,
                        target: expected_target,
                        pre_bytes: Arc::clone(&orig_bytes),
                        expected_post_hash: Some(post_hash),
                        permissions: Some(orig_permissions),
                    });
                } else if record_undo {
                    *undo_unavailable = true;
                }
                diff_inputs.push(DiffInput {
                    kind: "M",
                    header_old: disp.clone(),
                    header_new: disp,
                    orig: (!oversized).then_some(orig_bytes),
                    new: (!oversized).then_some(new_bytes),
                    oversized,
                });
            }
            PreparedHunk::Move {
                from_key,
                to_key,
                full_from,
                full_to,
                expected_from,
                expected_to,
                from_permissions,
                orig_bytes,
                new_bytes,
                post_hash,
                ..
            } => {
                let disp_from = context::display_relative_path(&full_from, cwd);
                let disp_to = context::display_relative_path(&full_to, cwd);
                summary_lines.push(format!("R {disp_from} -> {disp_to}"));
                files_json.push(json!({ "op": "move", "from": disp_from, "path": disp_to }));
                let oversized = orig_bytes.len() > MAX_DIFF_INPUT_BYTES
                    || new_bytes.len() > MAX_DIFF_INPUT_BYTES;
                if record_undo && !*undo_unavailable && orig_bytes.len() <= MAX_SNAPSHOT_BYTES {
                    undo_ops.push(UndoOp::RevertMove {
                        from_key,
                        to_key,
                        from_path: full_from,
                        to_path: full_to,
                        from_target: expected_from,
                        to_target: expected_to,
                        pre_bytes: Arc::clone(&orig_bytes),
                        post_hash,
                        permissions: Some(from_permissions),
                    });
                } else if record_undo {
                    *undo_unavailable = true;
                }
                diff_inputs.push(DiffInput {
                    kind: "R",
                    header_old: disp_from,
                    header_new: disp_to,
                    orig: (!oversized).then_some(orig_bytes),
                    new: (!oversized).then_some(new_bytes),
                    oversized,
                });
            }
        }
    }

    (summary_lines, files_json, undo_ops, diff_inputs)
}

#[async_trait]
impl AgentTool for ApplyPatchTool {
    fn name(&self) -> &str {
        "apply_patch"
    }

    fn description(&self) -> &str {
        APPLY_PATCH_DESCRIPTION
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "patch": {
                    "type": "string",
                    "description": "Patch payload wrapped in '*** Begin Patch' and '*** End Patch'"
                }
            },
            "required": ["patch"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn input_examples(&self) -> Vec<serde_json::Value> {
        vec![json!({
            "patch": "*** Begin Patch\n*** Update File: src/lib.rs\n@@ fn greet() {\n-    println!(\"hi\");\n+    println!(\"hello\");\n }\n*** End Patch"
        })]
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(false)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }

        let effective_policy = context::effective_write_path_policy(
            &self.cwd,
            &self.path_policy,
            self.sandbox_config.as_ref(),
        )?;
        let raw_patch = extract_patch_input(&params)
            .ok_or_else(|| "Missing required parameter 'patch'".to_string())?;
        let hunks = parse_patch(raw_patch)?;
        let inspected_targets = parse_inspected_targets(&params)?;

        let mut resolved = Vec::with_capacity(hunks.len());
        let mut lock_paths = Vec::with_capacity(hunks.len() * 2);

        for hunk in hunks {
            match hunk {
                PatchHunk::AddFile { path, contents } => {
                    let full_path = context::resolve_path(&self.cwd, &effective_policy, &path)?;
                    let lock_target = resolve_write_target_checked(&full_path).await?;
                    effective_policy.validate(&lock_target)?;
                    lock_paths.push(lock_target);
                    resolved.push(ResolvedHunk::Add {
                        raw_path: path,
                        full_path,
                        contents,
                    });
                }
                PatchHunk::DeleteFile { path } => {
                    let full_path = context::resolve_path(&self.cwd, &effective_policy, &path)?;
                    let lock_target = resolve_write_target_checked(&full_path).await?;
                    effective_policy.validate(&lock_target)?;
                    lock_paths.push(lock_target);
                    resolved.push(ResolvedHunk::Delete {
                        raw_path: path,
                        full_path,
                    });
                }
                PatchHunk::UpdateFile {
                    path,
                    move_to: None,
                    chunks,
                } => {
                    let full_path = context::resolve_path(&self.cwd, &effective_policy, &path)?;
                    let lock_target = resolve_write_target_checked(&full_path).await?;
                    effective_policy.validate(&lock_target)?;
                    lock_paths.push(lock_target);
                    resolved.push(ResolvedHunk::Update {
                        raw_path: path,
                        full_path,
                        chunks,
                    });
                }
                PatchHunk::UpdateFile {
                    path,
                    move_to: Some(dest),
                    chunks,
                } => {
                    let full_from = context::resolve_path(&self.cwd, &effective_policy, &path)?;
                    let full_to = context::resolve_path(&self.cwd, &effective_policy, &dest)?;
                    let lock_from = resolve_write_target_checked(&full_from).await?;
                    let lock_to = resolve_write_target_checked(&full_to).await?;
                    effective_policy.validate(&lock_from)?;
                    effective_policy.validate(&lock_to)?;
                    lock_paths.push(lock_from);
                    lock_paths.push(lock_to);
                    resolved.push(ResolvedHunk::Move {
                        raw_from: path,
                        raw_to: dest,
                        full_from,
                        full_to,
                        chunks,
                    });
                }
            }
        }

        let undo_store = self.undo_store.clone();
        let path_policy = effective_policy;
        let cancel_inner = cancel.clone();

        with_file_mutation_queue_keys(&lock_paths, |keys| async move {
            let locked_keys: HashSet<String> = keys.into_iter().collect();
            let record_undo = undo_store.is_some();
            let (prepared, touched_keys, mut undo_unavailable) = prepare_patch_hunks(
                resolved,
                &locked_keys,
                &path_policy,
                inspected_targets.as_ref(),
                record_undo,
                &cancel_inner,
            )
            .await?;

            if cancel_inner.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }

            execute_patch_phase2_with_undo_guard(&prepared, undo_store.as_deref(), &touched_keys)
                .await?;
            crate::core::index::invalidate_workspace_index_for_path(&self.cwd);
            for item in &prepared {
                match item {
                    PreparedHunk::Add {
                        full_path,
                        expected_target,
                        ..
                    }
                    | PreparedHunk::Delete {
                        full_path,
                        expected_target,
                        ..
                    }
                    | PreparedHunk::Update {
                        full_path,
                        expected_target,
                        ..
                    } => {
                        crate::core::index::invalidate_workspace_index_for_path(full_path);
                        crate::core::index::invalidate_workspace_index_for_path(expected_target);
                    }
                    PreparedHunk::Move {
                        full_from,
                        expected_from,
                        full_to,
                        expected_to,
                        ..
                    } => {
                        crate::core::index::invalidate_workspace_index_for_path(full_from);
                        crate::core::index::invalidate_workspace_index_for_path(expected_from);
                        crate::core::index::invalidate_workspace_index_for_path(full_to);
                        crate::core::index::invalidate_workspace_index_for_path(expected_to);
                    }
                }
            }

            let file_count = prepared.len();
            let (summary_lines, files_json, undo_ops, diff_inputs) =
                collect_outputs_and_undo_ops(&self.cwd, prepared, record_undo, &mut undo_unavailable);

            let unit = if file_count == 1 { "file" } else { "files" };
            if let Some(store) = undo_store.as_ref() {
                if !undo_unavailable
                    && !undo_ops.is_empty()
                    && !store.push_transaction(format!("apply_patch ({file_count} {unit})"), undo_ops)
                {
                    undo_unavailable = true;
                }
                if undo_unavailable {
                    for key in &touched_keys {
                        store.invalidate_file_with_key(key);
                    }
                }
            }

            let diff = build_patch_diff(diff_inputs)
                .await
                .map_err(|e| format!("Patch diff task failed: {e}"))?;

            let mut text = format!(
                "Success. Updated the following files:\n{}",
                summary_lines.join("\n")
            );
            if !diff.is_empty() {
                text.push_str("\n\n");
                text.push_str(&diff);
            }
            if record_undo && undo_unavailable {
                text.push_str("\n\n");
                text.push_str(UNDO_UNAVAILABLE_WARNING);
            }

            let details = json!({
                "files": files_json,
                "diff": diff,
            });

            Ok(AgentToolResult {
                content: vec![ToolResultContentBlock::Text(TextContent {
                    text,
                    text_signature: None,
                })],
                details: Some(details),
                ..Default::default()
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_mutation_queue::get_mutation_queue_key;
    use crate::UndoEditTool;

    #[tokio::test]
    async fn apply_patch_multi_file_add_update_move_delete_with_bom_crlf_and_atomic_validation() {
        let dir = crate::TempTestDir::new("apply_patch_multi");
        let store = Arc::new(EditUndoStore::new());
        let tool = ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());

        let desc = tool.description();
        for token in [
            "*** Begin Patch",
            "*** End Patch",
            "*** Add File:",
            "*** Update File:",
            "*** Move to:",
            "*** Delete File:",
            "*** End of File",
            "@@",
            "--- a/",
        ] {
            assert!(
                desc.contains(token),
                "tool.description() must document {token:?}"
            );
        }
        assert_eq!(tool.name(), "apply_patch");
        assert_eq!(tool.execution_mode(), ToolExecutionMode::Sequential);
        assert_eq!(tool.is_read_only(), Some(false));

        // Phase 1 failure on Hunk #2 leaves Hunk #1 AddFile completely unapplied.
        let target_path = dir.path().join("target.txt");
        std::fs::write(&target_path, "hello\n").unwrap();
        let bad_patch = concat!(
            "*** Begin Patch\n",
            "*** Add File: nope.txt\n",
            "+should not exist\n",
            "*** Update File: target.txt\n",
            "@@\n",
            "-DOES NOT EXIST\n",
            "+replaced\n",
            "*** End Patch\n",
        );
        assert!(tool
            .execute(
                "tc_bad",
                json!({ "patch": bad_patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .is_err());
        assert!(!dir.path().join("nope.txt").exists());
        assert_eq!(std::fs::read_to_string(&target_path).unwrap(), "hello\n");
        assert!(!store.has_transaction());

        // Full 4-file patch (Add, Update BOM+CRLF, Move+Edit, Delete) + transactional Undo.
        let mod_orig = b"\xEF\xBB\xBFfn a() {\r\n    let v = 1;\r\n}\r\n";
        let move_orig = b"line1\r\nline2\r\n";
        let dead_orig = b"\xEF\xBB\xBFobsolete\r\n";
        std::fs::write(dir.path().join("mod.rs"), mod_orig).unwrap();
        std::fs::write(dir.path().join("old_name.txt"), move_orig).unwrap();
        std::fs::write(dir.path().join("dead.txt"), dead_orig).unwrap();

        let patch = concat!(
            "*** Begin Patch\n",
            "*** Add File: sub/created.txt\n",
            "+hello\n",
            "+world\n",
            "*** Update File: mod.rs\n",
            "@@ fn a() {\n",
            "-    let v = 1;\n",
            "+    let v = 2;\n",
            "*** Update File: old_name.txt\n",
            "*** Move to: moved/new_name.txt\n",
            "@@\n",
            " line1\n",
            "-line2\n",
            "+line2_new\n",
            "*** Delete File: dead.txt\n",
            "*** End Patch\n",
        );

        let res = tool
            .execute(
                "tc_ok",
                json!({ "patch": patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("4-file patch must succeed");

        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/created.txt")).unwrap(),
            "hello\nworld\n"
        );
        assert_eq!(
            std::fs::read(dir.path().join("mod.rs")).unwrap(),
            b"\xEF\xBB\xBFfn a() {\r\n    let v = 2;\r\n}\r\n"
        );
        assert!(!dir.path().join("old_name.txt").exists());
        assert_eq!(
            std::fs::read(dir.path().join("moved/new_name.txt")).unwrap(),
            b"line1\r\nline2_new\r\n"
        );
        assert!(!dir.path().join("dead.txt").exists());

        let details = res.details.expect("details expected");
        let files = details.get("files").and_then(|v| v.as_array()).unwrap();
        assert_eq!(files.len(), 4);
        assert!(files.iter().any(|f| f == &json!({ "op": "add", "path": "sub/created.txt" })));
        assert!(files.iter().any(|f| f == &json!({ "op": "update", "path": "mod.rs" })));
        assert!(files.iter().any(|f| {
            f == &json!({ "op": "move", "from": "old_name.txt", "path": "moved/new_name.txt" })
        }));
        assert!(files.iter().any(|f| f == &json!({ "op": "delete", "path": "dead.txt" })));

        // Transactional undo_edit({ scope: "last_tx" }) reverts all 4 files atomically.
        let undo = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
        undo.execute(
            "u_tx",
            json!({ "scope": "last_tx" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("last_tx undo must succeed");

        assert!(!dir.path().join("sub/created.txt").exists());
        assert_eq!(std::fs::read(dir.path().join("mod.rs")).unwrap(), mod_orig);
        assert_eq!(
            std::fs::read(dir.path().join("old_name.txt")).unwrap(),
            move_orig
        );
        assert!(!dir.path().join("moved/new_name.txt").exists());
        assert_eq!(std::fs::read(dir.path().join("dead.txt")).unwrap(), dead_orig);
    }

    #[tokio::test]
    async fn apply_patch_case_only_rename_changes_real_dir_entry_case_and_undoes() {
        let dir = crate::TempTestDir::new("apply_patch_case_rename");
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let orig = b"\xEF\xBB\xBFfn old() {}\r\n";
        std::fs::write(sub.join("foo.rs"), orig).unwrap();

        let store = Arc::new(EditUndoStore::new());
        let tool = ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
        let patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: sub/foo.rs\n",
            "*** Move to: sub/Foo.rs\n",
            "@@\n",
            "-fn old() {}\n",
            "+fn renamed() {}\n",
            "*** End Patch\n",
        );

        tool.execute(
            "tc_case",
            json!({ "patch": patch }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("case-only rename must succeed");

        let after_entries: Vec<String> = std::fs::read_dir(&sub)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(after_entries, vec!["Foo.rs".to_string()]);
        assert_eq!(
            std::fs::read(sub.join("Foo.rs")).unwrap(),
            b"\xEF\xBB\xBFfn renamed() {}\r\n"
        );

        let undo = UndoEditTool::new(dir.path().to_path_buf(), store);
        undo.execute(
            "u_case",
            json!({ "scope": "last_tx" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("case-only undo must succeed");

        let undo_entries: Vec<String> = std::fs::read_dir(&sub)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(undo_entries, vec!["foo.rs".to_string()]);
        assert_eq!(std::fs::read(sub.join("foo.rs")).unwrap(), orig);
    }

    #[tokio::test]
    async fn apply_patch_phase2_writes_before_deletes_and_rolls_back_on_commit_error() {
        let dir = crate::TempTestDir::new("apply_patch_phase2_rb");
        let a_rs = dir.path().join("a.rs");
        let created_sub = dir.path().join("created_sub");
        std::fs::write(&a_rs, b"keep_me").unwrap();

        let store = Arc::new(EditUndoStore::new());
        let tool = ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());

        // Hunk #1 deletes a.rs, Hunk #2 creates created_sub/b.rs, Hunk #3 fails creating parent dir
        // created_sub/b.rs/impossible.rs during Phase 2 -> writes run before deletes so a.rs
        // must NEVER be deleted and created_sub must be cleanly rolled back.
        let patch = concat!(
            "*** Begin Patch\n",
            "*** Delete File: a.rs\n",
            "*** Add File: created_sub/b.rs\n",
            "+temporary\n",
            "*** Add File: created_sub/b.rs/impossible.rs\n",
            "+never\n",
            "*** End Patch\n",
        );

        let err = tool
            .execute(
                "tc_rb",
                json!({ "patch": patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            err.contains("parent directory") || err.contains("non-directory"),
            "unexpected Phase 2 error: {err}"
        );
        assert_eq!(std::fs::read(&a_rs).unwrap(), b"keep_me");
        assert!(!created_sub.exists(), "Phase 2 created dirs/files must roll back");
        assert!(!store.has_transaction());
    }

    #[tokio::test]
    async fn apply_patch_rejects_move_to_existing_target_and_incomplete_inspected_targets() {
        let dir = crate::TempTestDir::new("apply_patch_guards");
        let tool = ApplyPatchTool::new(dir.path().to_path_buf());

        // 1. Validate `patch` passes and missing `patch` (`{}` or legacy `input` key) fails JSON schema validation.
        let def = mehh_agent::tool_to_definition(&tool);
        let ok_tc = mehh_ai::ToolCall {
            id: "1".into(),
            name: "apply_patch".into(),
            arguments: json!({ "patch": "*** Begin Patch\n*** End Patch" })
                .as_object()
                .unwrap()
                .clone(),
            arguments_error: None,
            thought_signature: None,
        };
        assert!(mehh_ai::validation::validate_tool_arguments(&def, &ok_tc).is_ok());
        for invalid_args in [json!({}), json!({ "input": "*** Begin Patch\n*** End Patch" })] {
            let bad_tc = mehh_ai::ToolCall {
                id: "1".into(),
                name: "apply_patch".into(),
                arguments: invalid_args.as_object().unwrap().clone(),
                arguments_error: None,
                thought_signature: None,
            };
            assert!(mehh_ai::validation::validate_tool_arguments(&def, &bad_tc).is_err());
        }

        // 2. Reject Move to existing destination, Add File existing, and WorkspaceOnly escape.
        std::fs::write(dir.path().join("src.txt"), "src\n").unwrap();
        std::fs::write(dir.path().join("existing.txt"), "exist\n").unwrap();
        let move_collide = concat!(
            "*** Begin Patch\n",
            "*** Update File: src.txt\n",
            "*** Move to: existing.txt\n",
            "*** End Patch\n",
        );
        assert!(tool
            .execute(
                "m1",
                json!({ "patch": move_collide }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join("existing.txt")).unwrap(), "exist\n");

        let add_collide = "*** Begin Patch\n*** Add File: existing.txt\n+clobber\n*** End Patch\n";
        assert!(tool
            .execute(
                "a1",
                json!({ "patch": add_collide }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .is_err());

        let policy_tool = ApplyPatchTool::new(dir.path().to_path_buf())
            .with_path_policy(PathPolicy::WorkspaceOnly(vec![dir.path().to_path_buf()]));
        let escape_patch = "*** Begin Patch\n*** Add File: ../escape.txt\n+bad\n*** End Patch\n";
        assert!(policy_tool
            .execute(
                "p1",
                json!({ "patch": escape_patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .is_err());

        // 3. Reject cross-hunk case collision when platform folds case (Windows/macOS).
        std::fs::write(dir.path().join("dup.txt"), "v1\n").unwrap();
        if get_mutation_queue_key(&dir.path().join("dup.txt"))
            == get_mutation_queue_key(&dir.path().join("DUP.txt"))
        {
            let dup_patch = concat!(
                "*** Begin Patch\n",
                "*** Update File: dup.txt\n",
                "@@\n",
                "-v1\n",
                "+v2\n",
                "*** Delete File: DUP.txt\n",
                "*** End Patch\n",
            );
            assert!(tool
                .execute(
                    "d1",
                    json!({ "patch": dup_patch }).as_object().unwrap().clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .is_err());
            assert_eq!(std::fs::read_to_string(dir.path().join("dup.txt")).unwrap(), "v1\n");
        }

        // 4. Reject Delete File on symlink if symlinks supported on host.
        let sym_target = dir.path().join("real.txt");
        let sym_link = dir.path().join("link.txt");
        std::fs::write(&sym_target, "keep\n").unwrap();
        if create_file_symlink_if_supported(&sym_target, &sym_link) {
            let del_sym = "*** Begin Patch\n*** Delete File: link.txt\n*** End Patch\n";
            assert!(tool
                .execute(
                    "s1",
                    json!({ "patch": del_sym }).as_object().unwrap().clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .is_err());
            assert!(sym_target.exists());
        }

        // 5. Reject incomplete/mismatched INSPECTED_TARGETS_ARG, and accept complete map (via `input` alias).
        let move_patch = concat!(
            "*** Begin Patch\n",
            "*** Add File: added.txt\n",
            "+hi\n",
            "*** Update File: src.txt\n",
            "*** Move to: dst.txt\n",
            "*** End Patch\n",
        );
        let src_canon = context::canonicalize_lossy(&dir.path().join("src.txt"));
        let dst_canon = context::canonicalize_lossy(&dir.path().join("dst.txt"));
        let add_canon = context::canonicalize_lossy(&dir.path().join("added.txt"));
        for bad_targets in [
            json!("malformed"),
            json!({}),
            json!({ "added.txt": add_canon.to_string_lossy(), "src.txt": src_canon.to_string_lossy() }),
            json!({
                "added.txt": add_canon.to_string_lossy(),
                "src.txt": src_canon.to_string_lossy(),
                "dst.txt": dir.path().join("wrong.txt").to_string_lossy()
            }),
        ] {
            let mut p = json!({ "input": move_patch }).as_object().unwrap().clone();
            p.insert(mehh_agent::INSPECTED_TARGETS_ARG.to_string(), bad_targets);
            assert!(
                tool.execute("it_bad", p, CancellationToken::new(), None)
                    .await
                    .is_err(),
                "incomplete or mismatched INSPECTED_TARGETS_ARG must fail closed"
            );
            assert!(!dir.path().join("added.txt").exists());
            assert!(dir.path().join("src.txt").exists());
        }

        let mut good_p = json!({ "input": move_patch }).as_object().unwrap().clone();
        good_p.insert(
            mehh_agent::INSPECTED_TARGETS_ARG.to_string(),
            json!({
                "added.txt": add_canon.to_string_lossy(),
                "src.txt": src_canon.to_string_lossy(),
                "dst.txt": dst_canon.to_string_lossy()
            }),
        );
        tool.execute("it_ok", good_p, CancellationToken::new(), None)
            .await
            .expect("complete INSPECTED_TARGETS_ARG must succeed");
        assert!(dir.path().join("added.txt").exists());
        assert!(!dir.path().join("src.txt").exists());
        assert!(dir.path().join("dst.txt").exists());
    }

    fn create_file_symlink_if_supported(target: &Path, link: &Path) -> bool {
        let res = {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(target, link)
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link)
            }
            #[cfg(not(any(windows, unix)))]
            {
                Err::<(), _>(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "unsupported",
                ))
            }
        };
        res.is_ok()
    }

    fn create_dir_symlink_if_supported(target: &Path, link: &Path) -> bool {
        let res = {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(target, link)
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link)
            }
            #[cfg(not(any(windows, unix)))]
            {
                Err::<(), _>(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "unsupported",
                ))
            }
        };
        res.is_ok()
    }

    fn remove_dir_symlink(link: &Path) {
        #[cfg(windows)]
        {
            std::fs::remove_dir(link).unwrap();
        }
        #[cfg(not(windows))]
        {
            std::fs::remove_file(link).unwrap();
        }
    }

    #[tokio::test]
    async fn apply_patch_oversized_undo_invalidation_and_none_store_suppresses_warning() {
        let dir = crate::TempTestDir::new("apply_patch_oversized");
        let small = dir.path().join("small.txt");
        let big = dir.path().join("big.txt");
        std::fs::write(&small, "v1\n").unwrap();
        let big_v1 = format!("{}a\ntail\n", "x".repeat(MAX_SNAPSHOT_BYTES + 256));
        std::fs::write(&big, &big_v1).unwrap();

        let store = Arc::new(EditUndoStore::new());
        let tool_with_store =
            ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());

        // Give small.txt a prior undo snapshot.
        let small_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: small.txt\n",
            "@@\n",
            "-v1\n",
            "+v2\n",
            "*** End Patch\n",
        );
        tool_with_store
            .execute(
                "tc_small",
                json!({ "patch": small_patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("small update should succeed");
        assert!(store.has_transaction());

        // Updating small.txt alongside oversized big.txt invalidates small.txt and emits warning.
        let combo_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: small.txt\n",
            "@@\n",
            "-v2\n",
            "+v3\n",
            "*** Update File: big.txt\n",
            "@@\n",
            "-tail\n",
            "+tail2\n",
            "*** End Patch\n",
        );
        let res = tool_with_store
            .execute(
                "tc_combo",
                json!({ "patch": combo_patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("oversized combo patch should succeed");
        let res_text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text content"),
        };
        assert!(
            res_text.contains(UNDO_UNAVAILABLE_WARNING),
            "expected undo warning with store attached, got: {res_text}"
        );
        assert!(
            !store.has_transaction(),
            "prior transaction touching small.txt must be invalidated"
        );

        let undo = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
        assert!(
            undo.execute(
                "u_small",
                json!({ "path": "small.txt" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .is_err(),
            "small.txt per-file undo snapshot must be invalidated"
        );

        // When undo_store is None, oversized updates must suppress UNDO_UNAVAILABLE_WARNING.
        let tool_no_store = ApplyPatchTool::new(dir.path().to_path_buf());
        let big_only_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: big.txt\n",
            "@@\n",
            "-tail2\n",
            "+tail3\n",
            "*** End Patch\n",
        );
        let res_no_store = tool_no_store
            .execute(
                "tc_no_store",
                json!({ "patch": big_only_patch })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("oversized patch without undo_store should succeed");
        let no_store_text = match &res_no_store.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text content"),
        };
        assert!(
            !no_store_text.contains(UNDO_UNAVAILABLE_WARNING),
            "must suppress undo warning when undo_store is None, got: {no_store_text}"
        );
    }

    #[test]
    fn collect_outputs_marks_undo_unavailable_for_oversized_delete_update_and_move() {
        let dir = crate::TempTestDir::new("collect_oversized_undo");
        let small = dir.path().join("small.txt");
        let big = dir.path().join("big.txt");
        let moved = dir.path().join("moved.txt");
        std::fs::write(&small, "hi\n").unwrap();
        let perms = std::fs::metadata(&small).unwrap().permissions();
        let big_bytes: Arc<[u8]> = Arc::from(vec![b'x'; MAX_SNAPSHOT_BYTES + 1]);
        let small_bytes: Arc<[u8]> = Arc::from(b"hi\n".as_slice());

        let make_small_add = || PreparedHunk::Add {
            queue_key: "k_small".to_string(),
            full_path: small.clone(),
            expected_target: small.clone(),
            new_bytes: Arc::clone(&small_bytes),
            post_hash: sha256_bytes(&small_bytes),
        };

        let cases = [
            (
                "delete_present",
                PreparedHunk::Delete {
                    raw_path: "big.txt".to_string(),
                    queue_key: "k_big".to_string(),
                    full_path: big.clone(),
                    expected_target: big.clone(),
                    orig_bytes: DeleteBytes::Present(Arc::clone(&big_bytes)),
                    orig_permissions: perms.clone(),
                },
            ),
            (
                "update",
                PreparedHunk::Update {
                    queue_key: "k_big".to_string(),
                    full_path: big.clone(),
                    expected_target: big.clone(),
                    orig_permissions: perms.clone(),
                    orig_bytes: Arc::clone(&big_bytes),
                    new_bytes: Arc::clone(&small_bytes),
                    post_hash: sha256_bytes(&small_bytes),
                },
            ),
            (
                "move",
                PreparedHunk::Move {
                    raw_from: "big.txt".to_string(),
                    from_key: "k_big".to_string(),
                    to_key: "k_moved".to_string(),
                    full_from: big.clone(),
                    full_to: moved.clone(),
                    expected_from: big.clone(),
                    expected_to: moved.clone(),
                    is_case_only: false,
                    from_permissions: perms.clone(),
                    orig_bytes: Arc::clone(&big_bytes),
                    new_bytes: Arc::clone(&small_bytes),
                    post_hash: sha256_bytes(&small_bytes),
                },
            ),
        ];

        for (label, oversized) in cases {
            let mut undo_unavailable = false;
            let _ = collect_outputs_and_undo_ops(
                dir.path(),
                vec![make_small_add(), oversized],
                true,
                &mut undo_unavailable,
            );
            assert!(
                undo_unavailable,
                "{label} exceeding MAX_SNAPSHOT_BYTES must set undo_unavailable"
            );
        }

        // With record_undo = false, undo_unavailable stays false and no ops are queued.
        let mut undo_unavailable = false;
        let (_, _, undo_ops, _) = collect_outputs_and_undo_ops(
            dir.path(),
            vec![
                make_small_add(),
                PreparedHunk::Update {
                    queue_key: "k_big".to_string(),
                    full_path: big.clone(),
                    expected_target: big,
                    orig_permissions: perms,
                    orig_bytes: big_bytes,
                    new_bytes: small_bytes,
                    post_hash: [0u8; 32],
                },
            ],
            false,
            &mut undo_unavailable,
        );
        assert!(!undo_unavailable);
        assert!(undo_ops.is_empty());
    }

    #[tokio::test]
    async fn apply_patch_symlinks_retargeted_ancestor_undo_guard_and_noop_cancel() {
        let dir = crate::TempTestDir::new("apply_patch_symlinks");
        let store = Arc::new(EditUndoStore::new());
        let tool = ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());

        // 1. Pre-cancelled token and no-op update errors.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let cancel_err = tool
            .execute(
                "c1",
                json!({ "patch": "*** Begin Patch\n*** Add File: c.txt\n+x\n*** End Patch\n" })
                    .as_object()
                    .unwrap()
                    .clone(),
                cancelled,
                None,
            )
            .await
            .unwrap_err();
        assert!(cancel_err.contains("cancelled"), "got: {cancel_err}");
        assert!(!dir.path().join("c.txt").exists());

        std::fs::write(dir.path().join("same.txt"), "hello\n").unwrap();
        let noop_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: same.txt\n",
            "@@\n",
            "-hello\n",
            "+hello\n",
            "*** End Patch\n",
        );
        let noop_err = tool
            .execute(
                "noop",
                json!({ "patch": noop_patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(noop_err.contains("identical content"), "got: {noop_err}");

        // 2. File symlinks (skip gracefully on platforms/users without symlink privilege).
        let dangling_link = dir.path().join("dangling.txt");
        if create_file_symlink_if_supported(&dir.path().join("nonexistent_target.txt"), &dangling_link) {
            let add_over_dangling =
                "*** Begin Patch\n*** Add File: dangling.txt\n+hi\n*** End Patch\n";
            assert!(
                tool.execute(
                    "s_add",
                    json!({ "patch": add_over_dangling })
                        .as_object()
                        .unwrap()
                        .clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .is_err(),
                "must refuse Add File over dangling symlink"
            );

            let real_file = dir.path().join("real_sym.txt");
            let file_link = dir.path().join("link_sym.txt");
            std::fs::write(&real_file, "line1\n").unwrap();
            assert!(create_file_symlink_if_supported(&real_file, &file_link));

            let move_sym = concat!(
                "*** Begin Patch\n",
                "*** Update File: link_sym.txt\n",
                "*** Move to: moved_sym.txt\n",
                "*** End Patch\n",
            );
            assert!(
                tool.execute(
                    "s_move",
                    json!({ "patch": move_sym }).as_object().unwrap().clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .is_err(),
                "must refuse Move of a symlink"
            );

            // Update through file symlink updates real target and last_tx undo restores it.
            let upd_sym = concat!(
                "*** Begin Patch\n",
                "*** Update File: link_sym.txt\n",
                "@@\n",
                "-line1\n",
                "+line2\n",
                "*** End Patch\n",
            );
            tool.execute(
                "s_upd",
                json!({ "patch": upd_sym }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("update through file symlink should succeed");
            assert_eq!(std::fs::read_to_string(&real_file).unwrap(), "line2\n");

            let undo = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
            undo.execute(
                "u_sym",
                json!({ "scope": "last_tx" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("last_tx undo through file symlink should restore real target");
            assert_eq!(std::fs::read_to_string(&real_file).unwrap(), "line1\n");
        }

        // 3. Ancestor directory symlink retargeting must be caught by canonical UndoOp target.
        let dir_a = dir.path().join("dir_a");
        let dir_b = dir.path().join("dir_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::write(dir_a.join("a.txt"), "orig_a\n").unwrap();
        std::fs::write(dir_b.join("a.txt"), "orig_b\n").unwrap();
        let link_dir = dir.path().join("link_dir");
        if create_dir_symlink_if_supported(&dir_a, &link_dir) {
            let patch_a = concat!(
                "*** Begin Patch\n",
                "*** Update File: link_dir/a.txt\n",
                "@@\n",
                "-orig_a\n",
                "+edited_a\n",
                "*** End Patch\n",
            );
            tool.execute(
                "anc_ok",
                json!({ "patch": patch_a }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("update via link_dir should succeed");
            assert_eq!(std::fs::read_to_string(dir_a.join("a.txt")).unwrap(), "edited_a\n");

            remove_dir_symlink(&link_dir);
            assert!(create_dir_symlink_if_supported(&dir_b, &link_dir));

            let undo = UndoEditTool::new(dir.path().to_path_buf(), store);
            let undo_err = undo
                .execute(
                    "anc_undo",
                    json!({ "scope": "last_tx" }).as_object().unwrap().clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                undo_err.contains("target changed"),
                "expected canonical target mismatch error, got: {undo_err}"
            );
            assert_eq!(
                std::fs::read_to_string(dir_b.join("a.txt")).unwrap(),
                "orig_b\n",
                "dir_b/a.txt must remain untouched after ancestor symlink retargeting"
            );
        }
    }

    #[tokio::test]
    async fn apply_patch_phase2_rollback_restores_updated_file_case_rename_and_orders_oversized_deletes() {
        let dir = crate::TempTestDir::new("apply_patch_rb_full");
        let keep_txt = dir.path().join("keep.txt");
        std::fs::write(&keep_txt, "before\n").unwrap();

        let store = Arc::new(EditUndoStore::new());
        let tool = ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());

        // 1. Update + invalid Add parent fails Phase 2 -> RestoreFile brings keep.txt back to "before\n".
        let rb_patch = concat!(
            "*** Begin Patch\n",
            "*** Update File: keep.txt\n",
            "@@\n",
            "-before\n",
            "+after\n",
            "*** Add File: sub/f.txt\n",
            "+temp\n",
            "*** Add File: sub/f.txt/impossible.txt\n",
            "+never\n",
            "*** End Patch\n",
        );
        assert!(tool
            .execute(
                "rb1",
                json!({ "patch": rb_patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .is_err());
        assert_eq!(std::fs::read_to_string(&keep_txt).unwrap(), "before\n");
        assert!(!dir.path().join("sub").exists());
        assert!(!store.has_transaction());

        // 2. Direct execute_patch_phase2: restorable deletes must run before PresentOversized deletes,
        //    and CaseRenameBack must restore original filename casing + bytes on error.
        let huge_path = dir.path().join("huge.bin");
        std::fs::write(&huge_path, b"pretend_oversized").unwrap();
        let sub = dir.path().join("case_dir");
        std::fs::create_dir_all(&sub).unwrap();
        let from_path = sub.join("foo.rs");
        let to_path = sub.join("Foo.rs");
        let missing_path = dir.path().join("missing.txt");
        std::fs::write(&from_path, b"fn old() {}\n").unwrap();

        let huge_perms = std::fs::metadata(&huge_path).unwrap().permissions();
        let from_perms = std::fs::metadata(&from_path).unwrap().permissions();
        let prepared = vec![
            PreparedHunk::Delete {
                raw_path: "huge.bin".to_string(),
                queue_key: get_mutation_queue_key(&huge_path),
                full_path: huge_path.clone(),
                expected_target: context::canonicalize_lossy(&huge_path),
                orig_bytes: DeleteBytes::PresentOversized,
                orig_permissions: huge_perms.clone(),
            },
            PreparedHunk::Move {
                raw_from: "case_dir/foo.rs".to_string(),
                from_key: get_mutation_queue_key(&from_path),
                to_key: get_mutation_queue_key(&to_path),
                full_from: from_path.clone(),
                full_to: to_path.clone(),
                expected_from: context::canonicalize_lossy(&from_path),
                expected_to: context::canonicalize_lossy(&to_path),
                is_case_only: true,
                from_permissions: from_perms,
                orig_bytes: Arc::from(b"fn old() {}\n".as_slice()),
                new_bytes: Arc::from(b"fn renamed() {}\n".as_slice()),
                post_hash: sha256_bytes(b"fn renamed() {}\n"),
            },
            PreparedHunk::Delete {
                raw_path: "missing.txt".to_string(),
                queue_key: get_mutation_queue_key(&missing_path),
                full_path: missing_path.clone(),
                expected_target: context::canonicalize_lossy(&missing_path),
                orig_bytes: DeleteBytes::Present(Arc::from(b"x".as_slice())),
                orig_permissions: huge_perms.clone(),
            },
        ];

        let err = execute_patch_phase2(&prepared)
            .await
            .expect_err("missing.txt delete must fail Phase 2");
        assert!(!err.rollback_failed);
        assert!(err.message.contains("missing.txt"), "unexpected error: {:?}", err);
        assert!(
            huge_path.exists(),
            "oversized delete must NOT run before restorable delete failure"
        );
        assert_eq!(std::fs::read(&huge_path).unwrap(), b"pretend_oversized");

        let entries: Vec<String> = std::fs::read_dir(&sub)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries,
            vec!["foo.rs".to_string()],
            "CaseRenameBack rollback must restore exact original filename casing"
        );
        assert_eq!(std::fs::read(&from_path).unwrap(), b"fn old() {}\n");

        // 3. When an un-rollbackable PresentOversized step runs before a failing step,
        //    execute_patch_phase2_with_undo_guard must invalidate touched keys in EditUndoStore.
        let seeded_path = dir.path().join("seeded.txt");
        let seeded_key = get_mutation_queue_key(&seeded_path);
        std::fs::write(&seeded_path, b"new").unwrap();
        let seeded_snap = crate::FileSnapshot::Existed {
            bytes: b"old".to_vec(),
            timestamp_ms: 0,
            target: context::canonicalize_lossy(&seeded_path),
            permissions: None,
        };
        assert!(store.push_snapshot(&seeded_path, seeded_snap));
        assert!(store.has_snapshot(&seeded_path));

        let unrollbackable_prepared = vec![
            PreparedHunk::Delete {
                raw_path: "huge.bin".to_string(),
                queue_key: get_mutation_queue_key(&huge_path),
                full_path: huge_path.clone(),
                expected_target: context::canonicalize_lossy(&huge_path),
                orig_bytes: DeleteBytes::PresentOversized,
                orig_permissions: huge_perms.clone(),
            },
            PreparedHunk::Delete {
                raw_path: "missing.txt".to_string(),
                queue_key: get_mutation_queue_key(&missing_path),
                full_path: missing_path.clone(),
                expected_target: context::canonicalize_lossy(&missing_path),
                orig_bytes: DeleteBytes::PresentOversized,
                orig_permissions: huge_perms,
            },
        ];
        let touched = vec![seeded_key.clone()];
        let guard_err =
            execute_patch_phase2_with_undo_guard(&unrollbackable_prepared, Some(&store), &touched)
                .await
                .expect_err("un-rollbackable Phase 2 failure must return Err");
        assert!(guard_err.contains("rollback also failed"), "got: {guard_err}");
        assert!(
            !store.has_snapshot(&seeded_path),
            "stale undo snapshots for touched keys must be invalidated on rollback failure"
        );
    }

    #[tokio::test]
    async fn apply_patch_normalizes_details_files_with_display_relative_path() {
        let dir = crate::TempTestDir::new("apply_patch_rel_details");
        let sub = dir.path().join("src");
        std::fs::create_dir_all(&sub).unwrap();
        let file_path = sub.join("lib.rs");
        std::fs::write(&file_path, "pub fn x() {}\n").unwrap();

        let abs_str = file_path.to_string_lossy().into_owned();
        let patch = format!(
            "*** Begin Patch\n*** Update File: {abs_str}\n@@\n-pub fn x() {{}}\n+pub fn y() {{}}\n*** End Patch\n"
        );
        let tool = ApplyPatchTool::new(dir.path().to_path_buf());
        let res = tool
            .execute(
                "rel1",
                json!({ "patch": patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let files = res
            .details
            .as_ref()
            .and_then(|d| d.get("files"))
            .and_then(|v| v.as_array())
            .unwrap();
        assert_eq!(files[0]["path"], "src/lib.rs");
    }

    #[tokio::test]
    async fn cross_path_move_and_rollback_preserve_permissions() {
        let dir = crate::TempTestDir::new("apply_patch_move_perms");
        let src = dir.path().join("src_exec.sh");
        let dst = dir.path().join("dst_exec.sh");
        std::fs::write(&src, "hello\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let tool = ApplyPatchTool::new(dir.path().to_path_buf());
        let patch = "*** Begin Patch\n*** Update File: src_exec.sh\n*** Move to: dst_exec.sh\n@@\n-hello\n+world\n*** End Patch\n";
        tool.execute(
            "mv_perms",
            json!({ "patch": patch }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert!(dst.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "cross-path move must preserve executable mode");
        }
    }

    #[tokio::test]
    async fn apply_patch_rejects_echoed_read_anchors_on_normal_files() {
        let dir = crate::TempTestDir::new("apply_patch_anchor_guard");
        let existing = dir.path().join("src.rs");
        std::fs::write(&existing, "fn a() {}\nfn b() {}\n").unwrap();

        let tool = ApplyPatchTool::new(dir.path().to_path_buf());
        // AddFile with echoed anchors
        let add_patch = "*** Begin Patch\n*** Add File: new.rs\n+1#ab|fn hi() {}\n+2#cd|fn bye() {}\n*** End Patch\n";
        let err_add = tool
            .execute(
                "tc_add",
                json!({ "patch": add_patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(err_add.contains("echoed ReadTool"), "got: {err_add}");
        assert!(!dir.path().join("new.rs").exists());

        // UpdateFile with echoed anchors
        let upd_patch = "*** Begin Patch\n*** Update File: src.rs\n@@\n-1#ab|fn a() {}\n+1#ab|fn a2() {}\n*** End Patch\n";
        let err_upd = tool
            .execute(
                "tc_upd",
                json!({ "patch": upd_patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(err_upd.contains("echoed ReadTool"), "got: {err_upd}");
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "fn a() {}\nfn b() {}\n"
        );

        // Original file legitimately containing N#xx| format must still be patchable
        let doc = dir.path().join("doc.txt");
        std::fs::write(&doc, "1#ab|example anchored line\n").unwrap();
        let doc_patch = "*** Begin Patch\n*** Update File: doc.txt\n@@\n-1#ab|example anchored line\n+1#ab|updated anchored line\n*** End Patch\n";
        tool.execute(
            "tc_doc",
            json!({ "patch": doc_patch }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            "1#ab|updated anchored line\n"
        );
    }

    #[test]
    fn apply_patch_parameters_requires_patch() {
        let dir = crate::TempTestDir::new("apply_patch_req");
        let tool = ApplyPatchTool::new(dir.path().to_path_buf());
        let schema = tool.parameters();
        let required = schema["required"]
            .as_array()
            .expect("apply_patch parameters must include required array");
        assert!(required.iter().any(|v| v.as_str() == Some("patch")));
    }
}
