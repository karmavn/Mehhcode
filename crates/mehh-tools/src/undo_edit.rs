use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_ai::{TextContent, ToolResultContentBlock};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::core::context::{self, PathPolicy};
use crate::core::fs::{
    atomic_write_checked_with_permissions, create_parent_dirs_with_rollback,
    parse_inspected_targets, read_file_bounded, remove_file_clearing_readonly_checked,
    run_rollback, MAX_DIFF_INPUT_BYTES,
};
use crate::core::output::truncate_head;
use crate::file_mutation_queue::{
    get_mutation_queue_key, with_file_mutation_queue_key, with_file_mutation_queue_keys,
};

const MAX_DIFF_BYTES: usize = 64 * 1024;
const MAX_SNAPSHOTS_PER_FILE: usize = 20;
const MAX_TOTAL_UNDO_ENTRIES: usize = 1024;
const MAX_TRANSACTIONS: usize = 128;
pub const MAX_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TOTAL_UNDO_BYTES: usize = 16 * 1024 * 1024;

/// Appended to edit/write results when no snapshot could be recorded, so the
/// caller is not left believing `undo_edit` will be able to revert the change.
pub(crate) const UNDO_UNAVAILABLE_WARNING: &str = "Warning: undo is unavailable for this change (the previous content was too large to snapshot); undo_edit cannot revert it.";

#[derive(Debug, Clone)]
pub enum FileSnapshot {
    Existed {
        bytes: Vec<u8>,
        timestamp_ms: i64,
        /// Target approved when the snapshot was taken. Without it a later
        /// symlink swap would make undo write the old bytes into a new target.
        target: PathBuf,
        permissions: Option<std::fs::Permissions>,
    },
    DidNotExist {
        /// Target approved when the creation was recorded.
        target: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub enum UndoOp {
    RestoreExisted {
        queue_key: String,
        path: PathBuf,
        target: PathBuf,
        pre_bytes: Arc<[u8]>,
        /// `None` when the original file was deleted (expects target to be absent unless forced).
        expected_post_hash: Option<[u8; 32]>,
        permissions: Option<std::fs::Permissions>,
    },
    DeleteCreated {
        queue_key: String,
        path: PathBuf,
        target: PathBuf,
        post_hash: [u8; 32],
    },
    RevertMove {
        from_key: String,
        to_key: String,
        from_path: PathBuf,
        to_path: PathBuf,
        from_target: PathBuf,
        to_target: PathBuf,
        pre_bytes: Arc<[u8]>,
        post_hash: [u8; 32],
        permissions: Option<std::fs::Permissions>,
    },
}

impl UndoOp {
    fn touches_key(&self, key: &str) -> bool {
        match self {
            UndoOp::RestoreExisted { queue_key, .. } | UndoOp::DeleteCreated { queue_key, .. } => {
                queue_key == key
            }
            UndoOp::RevertMove {
                from_key, to_key, ..
            } => from_key == key || to_key == key,
        }
    }

    fn pre_bytes(&self) -> Option<&Arc<[u8]>> {
        match self {
            UndoOp::RestoreExisted { pre_bytes, .. } | UndoOp::RevertMove { pre_bytes, .. } => {
                Some(pre_bytes)
            }
            UndoOp::DeleteCreated { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UndoTransaction {
    pub id: u64,
    pub summary: String,
    pub ops: Vec<UndoOp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MoveTxState {
    Latest,
    OlderActive,
    Detached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TopMoveEndpoint {
    pub from_path: PathBuf,
    pub to_path: PathBuf,
    pub state: MoveTxState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoTarget {
    pub queue_key: String,
    pub path: PathBuf,
    pub recorded_target: PathBuf,
}

#[derive(Debug, Clone)]
pub struct UndoPreview {
    pub id: u64,
    pub paths: Vec<PathBuf>,
    pub has_drift: bool,
}

#[derive(Debug, Clone)]
pub struct TransactionUndoReport {
    pub id: u64,
    pub summary: String,
    pub files_reverted: Vec<PathBuf>,
    pub diff: String,
}

mod diff;
mod prepare;
mod rollback;
mod store;
use diff::build_transaction_undo_diff;
use prepare::{prepare_transaction_undo, DiskSnapshot, PreparedUndoOp};
#[cfg(test)]
use prepare::SnapshotBudget;
use rollback::execute_transaction_undo_phase2;
#[cfg(test)]
use rollback::{delete_checked_target, record_write_rollback};
use store::*;

#[derive(Debug, Default)]
pub struct EditUndoStore {
    inner: Mutex<EditUndoStoreInner>,
}

impl EditUndoStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(EditUndoStoreInner::default()),
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, EditUndoStoreInner> {
        mehh_ai::lock_recover(&self.inner)
    }

    /// Clears all per-file snapshots and transactions from memory.
    pub fn clear(&self) {
        let mut inner = self.lock_inner();
        inner.snapshots.clear();
        inner.transactions.clear();
        inner.order.clear();
        inner.total_bytes = 0;
        inner.next_file_revision = inner.next_file_revision.wrapping_add(1).max(1);
        inner.clear_revision_floor = inner.next_file_revision;
        inner.file_revisions.clear();
        inner.empty_revision_keys.clear();
    }

    pub fn has_transaction(&self) -> bool {
        !self.lock_inner().transactions.is_empty()
    }

    pub fn peek_last_transaction_targets(&self) -> Option<(u64, Vec<UndoTarget>)> {
        let inner = self.lock_inner();
        let tx = inner.transactions.back()?;
        let mut targets = Vec::with_capacity(tx.ops.len());
        for op in &tx.ops {
            match op {
                UndoOp::RestoreExisted {
                    queue_key,
                    path,
                    target,
                    ..
                }
                | UndoOp::DeleteCreated {
                    queue_key,
                    path,
                    target,
                    ..
                } => {
                    targets.push(UndoTarget {
                        queue_key: queue_key.clone(),
                        path: path.clone(),
                        recorded_target: target.clone(),
                    });
                }
                UndoOp::RevertMove {
                    from_key,
                    to_key,
                    from_path,
                    to_path,
                    from_target,
                    to_target,
                    ..
                } => {
                    targets.push(UndoTarget {
                        queue_key: from_key.clone(),
                        path: from_path.clone(),
                        recorded_target: from_target.clone(),
                    });
                    if to_key != from_key || to_path != from_path {
                        targets.push(UndoTarget {
                            queue_key: to_key.clone(),
                            path: to_path.clone(),
                            recorded_target: to_target.clone(),
                        });
                    }
                }
            }
        }
        Some((tx.id, targets))
    }

    /// Records a multi-file transaction and synchronized per-file snapshots atomically.
    pub fn push_transaction(&self, summary: String, ops: Vec<UndoOp>) -> bool {
        if ops.is_empty() {
            return false;
        }
        let mut seen = HashSet::new();
        let mut incoming_bytes = 0usize;
        let mut incoming_entries = 0usize;
        for op in &ops {
            if let Some(bytes) = op.pre_bytes() {
                if bytes.len() > MAX_SNAPSHOT_BYTES {
                    return false;
                }
                count_arc_slice(bytes, &mut seen, &mut incoming_bytes);
            }
            incoming_entries += match op {
                UndoOp::RevertMove {
                    from_key, to_key, ..
                } if from_key != to_key => 2,
                _ => 1,
            };
        }
        if incoming_entries > MAX_TOTAL_UNDO_ENTRIES || incoming_bytes > MAX_TOTAL_UNDO_BYTES {
            return false;
        }

        let mut inner = self.lock_inner();
        inner.evict_for_budget(incoming_entries, incoming_bytes);
        while inner.transactions.len() >= MAX_TRANSACTIONS {
            let Some(old_tx) = inner.transactions.pop_front() else {
                break;
            };
            inner.detach_tx_from_snapshots(old_tx.id);
        }

        let tx_id = inner.next_tx_id;
        inner.next_tx_id = inner.next_tx_id.wrapping_add(1).max(1);
        let ts = now_timestamp_ms();

        for op in &ops {
            match op {
                UndoOp::RestoreExisted {
                    queue_key,
                    target,
                    pre_bytes,
                    expected_post_hash,
                    permissions,
                    ..
                } => {
                    inner.push_stored_snapshot(
                        queue_key.clone(),
                        StoredSnapshot::Existed {
                            bytes: Arc::clone(pre_bytes),
                            timestamp_ms: ts,
                            target: target.clone(),
                            tx_id: Some(tx_id),
                            permissions: permissions.clone(),
                            post_hash: *expected_post_hash,
                            expected_deleted: expected_post_hash.is_none(),
                        },
                    );
                }
                UndoOp::DeleteCreated {
                    queue_key,
                    target,
                    post_hash,
                    ..
                } => {
                    inner.push_stored_snapshot(
                        queue_key.clone(),
                        StoredSnapshot::DidNotExist {
                            target: target.clone(),
                            tx_id: Some(tx_id),
                            post_hash: Some(*post_hash),
                        },
                    );
                }
                UndoOp::RevertMove {
                    from_key,
                    to_key,
                    from_path,
                    to_path,
                    pre_bytes,
                    ..
                } => {
                    inner.push_stored_snapshot(
                        from_key.clone(),
                        StoredSnapshot::MoveEndpoint {
                            from_path: from_path.clone(),
                            to_path: to_path.clone(),
                            pre_bytes: Some(Arc::clone(pre_bytes)),
                            tx_id: Some(tx_id),
                        },
                    );
                    if from_key != to_key {
                        inner.push_stored_snapshot(
                            to_key.clone(),
                            StoredSnapshot::MoveEndpoint {
                                from_path: from_path.clone(),
                                to_path: to_path.clone(),
                                pre_bytes: None,
                                tx_id: Some(tx_id),
                            },
                        );
                    }
                }
            }
        }

        inner.transactions.push_back(UndoTransaction {
            id: tx_id,
            summary,
            ops,
        });
        inner.recompute_total_bytes();
        true
    }

    /// Convenience wrapper recording a single `write`/`edit` mutation as a 1-op transaction.
    pub fn push_single_file_tx(
        &self,
        queue_key: String,
        path: PathBuf,
        target: PathBuf,
        pre_bytes: Option<Vec<u8>>,
        post_hash: [u8; 32],
        summary: String,
    ) -> bool {
        self.push_single_file_tx_with_permissions(
            queue_key, path, target, pre_bytes, post_hash, summary, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_single_file_tx_with_permissions(
        &self,
        queue_key: String,
        path: PathBuf,
        target: PathBuf,
        pre_bytes: Option<Vec<u8>>,
        post_hash: [u8; 32],
        summary: String,
        permissions: Option<std::fs::Permissions>,
    ) -> bool {
        let op = match pre_bytes {
            Some(bytes) => UndoOp::RestoreExisted {
                queue_key,
                path,
                target,
                pre_bytes: Arc::from(bytes),
                expected_post_hash: Some(post_hash),
                permissions,
            },
            None => UndoOp::DeleteCreated {
                queue_key,
                path,
                target,
                post_hash,
            },
        };
        self.push_transaction(summary, vec![op])
    }

    /// Records a standalone per-file snapshot, returning `true` only when it was stored.
    /// Returns `false` when the snapshot exceeds [`MAX_SNAPSHOT_BYTES`].
    pub fn push_snapshot(&self, path: &Path, snapshot: FileSnapshot) -> bool {
        let key = get_mutation_queue_key(path);
        self.push_snapshot_with_key(key, snapshot)
    }

    pub(crate) fn push_snapshot_with_key(&self, key: String, snapshot: FileSnapshot) -> bool {
        let size = match &snapshot {
            FileSnapshot::Existed { bytes, .. } => {
                if bytes.len() > MAX_SNAPSHOT_BYTES {
                    return false;
                }
                bytes.len()
            }
            FileSnapshot::DidNotExist { .. } => 0,
        };

        let mut inner = self.lock_inner();
        inner.evict_for_budget(1, size);
        inner.push_stored_snapshot(key, StoredSnapshot::from_public(snapshot, None));
        inner.recompute_total_bytes();
        true
    }

    /// Read the most recent snapshot without consuming it. Callers that write
    /// first and pop afterwards keep the undo history if the write fails.
    pub fn peek_snapshot(&self, path: &Path) -> Option<FileSnapshot> {
        let key = get_mutation_queue_key(path);
        self.peek_snapshot_with_key(&key)
    }

    pub(crate) fn top_move_endpoint_for_key(&self, key: &str) -> Option<TopMoveEndpoint> {
        let inner = self.lock_inner();
        match inner.snapshots.get(key).and_then(|history| history.back()) {
            Some(StoredSnapshot::MoveEndpoint {
                from_path,
                to_path,
                tx_id,
                ..
            }) => {
                let state = match *tx_id {
                    Some(tid) if inner.transactions.back().is_some_and(|t| t.id == tid) => {
                        MoveTxState::Latest
                    }
                    Some(tid) if inner.transactions.iter().any(|t| t.id == tid) => {
                        MoveTxState::OlderActive
                    }
                    _ => MoveTxState::Detached,
                };
                Some(TopMoveEndpoint {
                    from_path: from_path.clone(),
                    to_path: to_path.clone(),
                    state,
                })
            }
            _ => None,
        }
    }

    pub(crate) fn peek_snapshot_with_key(&self, key: &str) -> Option<FileSnapshot> {
        let inner = self.lock_inner();
        inner
            .snapshots
            .get(key)
            .and_then(|history| history.back())
            .and_then(StoredSnapshot::to_public)
    }

    fn peek_stored_snapshot_with_key(&self, key: &str) -> Option<StoredSnapshot> {
        let inner = self.lock_inner();
        inner
            .snapshots
            .get(key)
            .and_then(|history| history.back())
            .cloned()
    }

    /// Returns the monotonic per-file revision counter alongside any recorded target paths
    /// on the top snapshot for `resolved_target`, enabling post-approval TOCTOU detection on
    /// `undo_edit(path=...)`.
    pub fn peek_file_recorded_targets_with_rev(
        &self,
        resolved_target: &Path,
    ) -> (u64, Vec<PathBuf>) {
        let key = get_mutation_queue_key(resolved_target);
        let inner = self.lock_inner();
        let rev = inner.current_file_revision(&key);
        let targets = match inner.snapshots.get(&key).and_then(|history| history.back()) {
            Some(StoredSnapshot::Existed { target, .. })
            | Some(StoredSnapshot::DidNotExist { target, .. }) => vec![target.clone()],
            Some(StoredSnapshot::MoveEndpoint {
                from_path, to_path, ..
            }) => vec![from_path.clone(), to_path.clone()],
            None => Vec::new(),
        };
        (rev, targets)
    }

    pub fn pop_snapshot(&self, path: &Path) -> Option<FileSnapshot> {
        let key = get_mutation_queue_key(path);
        self.pop_snapshot_with_key(&key)
    }

    pub(crate) fn pop_snapshot_with_key(&self, key: &str) -> Option<FileSnapshot> {
        let mut inner = self.lock_inner();
        let (snapshot, is_empty) = {
            if let Some(history) = inner.snapshots.get_mut(key) {
                if matches!(history.back(), Some(StoredSnapshot::MoveEndpoint { .. })) {
                    return None;
                }
                let popped = history.pop_back();
                let empty = history.is_empty();
                (popped, empty)
            } else {
                (None, false)
            }
        };

        if let Some(snapshot) = snapshot {
            if let Some(pos) = inner.order.iter().rposition(|k| k == key) {
                inner.order.remove(pos);
            }
            if is_empty {
                inner.snapshots.remove(key);
            }
            if let Some(tid) = snapshot.tx_id() {
                let mut drop_tx = false;
                if let Some(tx) = inner.transactions.iter_mut().find(|t| t.id == tid) {
                    tx.ops.retain(|op| {
                        if matches!(op, UndoOp::RevertMove { .. }) {
                            true
                        } else {
                            !op.touches_key(key)
                        }
                    });
                    drop_tx = tx.ops.is_empty();
                }
                if drop_tx {
                    inner.remove_tx_by_id(tid, false);
                }
            }
            inner.bump_file_revision(key);
            inner.recompute_total_bytes();
            snapshot.to_public()
        } else {
            None
        }
    }

    pub fn has_snapshot(&self, path: &Path) -> bool {
        let key = get_mutation_queue_key(path);
        let inner = self.lock_inner();
        inner.snapshots.get(&key).is_some_and(|h| !h.is_empty())
    }

    /// Clears all recorded undo snapshots for `path`, drops transactions
    /// referencing it while preserving untouched sibling snapshots, and adjusts `total_bytes`.
    pub fn invalidate_file(&self, path: &Path) {
        let key = get_mutation_queue_key(path);
        self.invalidate_file_with_key(&key);
    }

    pub(crate) fn invalidate_file_with_key(&self, key: &str) {
        let mut inner = self.lock_inner();
        let removed_any = inner.snapshots.remove(key).is_some();
        inner.order.retain(|k| k != key);
        let affected_tids: Vec<u64> = inner
            .transactions
            .iter()
            .filter(|tx| tx.ops.iter().any(|op| op.touches_key(key)))
            .map(|tx| tx.id)
            .collect();
        for tid in &affected_tids {
            inner.remove_tx_by_id(*tid, false);
        }
        if removed_any || !affected_tids.is_empty() {
            inner.bump_file_revision(key);
            inner.recompute_total_bytes();
        }
    }

    pub async fn preview_last_transaction(
        &self,
        policy: &PathPolicy,
        cancel: &CancellationToken,
    ) -> Result<Option<UndoPreview>, String> {
        self.preview_with_policies(policy, policy, cancel).await
    }

    pub async fn preview_with_policies(
        &self,
        read: &PathPolicy,
        write: &PathPolicy,
        cancel: &CancellationToken,
    ) -> Result<Option<UndoPreview>, String> {
        if cancel.is_cancelled() { return Err("Tool execution cancelled".into()); }
        let Some((id, targets)) = self.peek_last_transaction_targets() else { return Ok(None) };
        let mut locks = Vec::new();
        for target in &targets {
            for path in [&target.path, &target.recorded_target] {
                read.validate(path)?;
                write.validate(path)?;
                locks.push(path.clone());
            }
        }
        locks.sort();
        locks.dedup();
        with_file_mutation_queue_keys(&locks, |_| async move {
            let current = || self.lock_inner().transactions.back().filter(|tx| tx.id == id).cloned()
                .ok_or_else(|| "Last transaction changed during preview".to_string());
            let tx = current()?;
            let mut paths = Vec::new();
            for target in targets {
                read.validate(&target.path)?;
                write.validate(&target.path)?;
                read.validate(&target.recorded_target)?;
                write.validate(&target.recorded_target)?;
                let current_target =
                    crate::core::fs::resolve_write_target_checked(&target.path).await?;
                read.validate(&current_target)?;
                write.validate(&current_target)?;
                if !crate::core::fs::targets_match(&current_target, &target.recorded_target) {
                    return Err("Undo target changed during preview".into());
                }
                paths.push(target.path);
            }
            let mut has_drift = false;
            let result = prepare::prepare_checked(&tx, write, false, None, cancel, &mut has_drift).await;
            if !has_drift { result?; }
            if cancel.is_cancelled() { return Err("Tool execution cancelled".into()); }
            current()?;
            paths.sort();
            paths.dedup();
            Ok(Some(UndoPreview { id, paths, has_drift }))
        }).await
    }

    pub async fn undo_last_transaction(
        &self,
        path_policy: &PathPolicy,
        force: bool,
        inspected_targets: Option<&HashMap<String, PathBuf>>,
    ) -> Result<TransactionUndoReport, String> {
        self.undo_last_transaction_cancellable(
            path_policy,
            force,
            inspected_targets,
            &CancellationToken::new(),
        )
        .await
    }

    pub async fn undo_last_transaction_cancellable(
        &self,
        path_policy: &PathPolicy,
        force: bool,
        inspected_targets: Option<&HashMap<String, PathBuf>>,
        cancel: &CancellationToken,
    ) -> Result<TransactionUndoReport, String> {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }
        let (tx_id, lock_paths) = {
            let inner = self.lock_inner();
            let tx = inner
                .transactions
                .back()
                .ok_or_else(|| "Undo is unavailable: no previous edit transaction was recorded".to_string())?;
            let mut paths = Vec::with_capacity(tx.ops.len() * 2);
            let mut seen_paths = HashSet::with_capacity(tx.ops.len() * 2);
            let mut push_unique = |p: &Path| {
                if seen_paths.insert(p.to_path_buf()) {
                    paths.push(p.to_path_buf());
                }
            };
            for op in &tx.ops {
                match op {
                    UndoOp::RestoreExisted { path, target, .. }
                    | UndoOp::DeleteCreated { path, target, .. } => {
                        push_unique(path);
                        push_unique(target);
                    }
                    UndoOp::RevertMove {
                        from_path,
                        to_path,
                        from_target,
                        to_target,
                        ..
                    } => {
                        push_unique(from_path);
                        push_unique(to_path);
                        push_unique(from_target);
                        push_unique(to_target);
                    }
                }
            }
            (tx.id, paths)
        };
        for p in &lock_paths {
            path_policy.validate(p)?;
        }

        with_file_mutation_queue_keys(&lock_paths, |_keys| async move {
            if cancel.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            let tx = {
                let inner = self.lock_inner();
                let back = inner.transactions.back().ok_or_else(|| {
                    "Undo is unavailable: the last edit transaction was already cleared".to_string()
                })?;
                if back.id != tx_id {
                    return Err(
                        "Last edit transaction changed concurrently; retry undo_edit".to_string(),
                    );
                }
                back.clone()
            };

            let prepared = prepare_transaction_undo(
                &tx,
                path_policy,
                force,
                inspected_targets,
                cancel,
            )
            .await?;
            if cancel.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            if let Err(err) = execute_transaction_undo_phase2(&prepared).await {
                if err.rollback_failed {
                    {
                        let mut inner = self.lock_inner();
                        inner.remove_tx_by_id(tx.id, true);
                    }
                    for p in &prepared {
                        match p {
                            PreparedUndoOp::RestoreExisted {
                                queue_key, path, ..
                            }
                            | PreparedUndoOp::DeleteCreated {
                                queue_key, path, ..
                            } => {
                                self.invalidate_file_with_key(queue_key);
                                crate::core::index::invalidate_workspace_index_for_path(path);
                            }
                            PreparedUndoOp::RevertMove {
                                from_key,
                                to_key,
                                from_path,
                                to_path,
                                ..
                            } => {
                                self.invalidate_file_with_key(from_key);
                                self.invalidate_file_with_key(to_key);
                                crate::core::index::invalidate_workspace_index_for_path(from_path);
                                if to_path != from_path {
                                    crate::core::index::invalidate_workspace_index_for_path(
                                        to_path,
                                    );
                                }
                            }
                        }
                    }
                }
                return Err(err.message);
            }

            {
                let mut inner = self.lock_inner();
                inner.remove_tx_by_id(tx.id, true);
                inner.recompute_total_bytes();
            }

            let mut files_reverted: Vec<PathBuf> = Vec::with_capacity(prepared.len());
            for p in &prepared {
                match p {
                    PreparedUndoOp::RestoreExisted { path, .. }
                    | PreparedUndoOp::DeleteCreated { path, .. } => {
                        files_reverted.push(path.clone());
                    }
                    PreparedUndoOp::RevertMove {
                        from_path, to_path, ..
                    } => {
                        files_reverted.push(from_path.clone());
                        if to_path != from_path {
                            files_reverted.push(to_path.clone());
                        }
                    }
                }
            }

            for reverted in &files_reverted {
                crate::core::index::invalidate_workspace_index_for_path(reverted);
            }

            let diff = build_transaction_undo_diff(prepared)
                .await
                .map_err(|e| format!("Undo diff task failed: {e}"))?;

            Ok(TransactionUndoReport {
                id: tx.id,
                summary: tx.summary,
                files_reverted,
                diff,
            })
        })
        .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UndoScope {
    File,
    LastTx,
}

#[derive(Debug, Clone)]
pub struct UndoEditTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub undo_store: Arc<EditUndoStore>,
    pub sandbox_config: Option<crate::SharedSandboxConfig>,
}

impl UndoEditTool {
    pub fn new(cwd: PathBuf, undo_store: Arc<EditUndoStore>) -> Self {
        Self {
            cwd,
            path_policy: PathPolicy::Unrestricted,
            undo_store,
            sandbox_config: None,
        }
    }

    pub fn with_path_policy(mut self, policy: PathPolicy) -> Self {
        self.path_policy = policy;
        self
    }

    pub fn with_sandbox_config(mut self, sandbox_config: crate::SharedSandboxConfig) -> Self {
        self.sandbox_config = Some(sandbox_config);
        self
    }

    /// Drift guard for single-file undo: without `force`, when a post-edit
    /// hash was recorded the current file must still match it (up to
    /// `MAX_TOTAL_UNDO_BYTES`).
    async fn verify_post_hash_bytes(
        target: &Path,
        expected: [u8; 32],
        force: bool,
        path_owned: &str,
    ) -> Result<(), String> {
        if force {
            return Ok(());
        }
        let bytes = read_file_bounded(target, MAX_TOTAL_UNDO_BYTES as u64)
            .await
            .map_err(|e| format!("Failed to read {path_owned} for undo: {e}"))?;
        match bytes {
            Some(bytes) if mehh_ai::sha256_bytes(&bytes) == expected => Ok(()),
            _ => Err(format!(
                "Refusing to undo {path_owned}: file changed since the edit was recorded (drift detected); pass force=true to undo anyway"
            )),
        }
    }

    async fn execute_single_file(
        &self,
        path_str: &str,
        effective_policy: &PathPolicy,
        params: &serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        force: bool,
    ) -> Result<AgentToolResult, String> {
        let full_path = context::resolve_path(&self.cwd, effective_policy, path_str)?;
        // Same revalidation as `write`/`edit`: bound to the inspector-approved
        // target so a swapped symlink cannot redirect the restore.
        let inspected_target = crate::core::fs::inspected_target(params, &full_path).await;
        // The requested path passed policy, but a dangling symlink can resolve
        // to a target outside the allowed roots. Validate the target itself.
        effective_policy.validate(&inspected_target)?;
        let undo_store = self.undo_store.clone();
        let cancel_inner = cancel.clone();
        let queue_target = inspected_target.clone();
        let path_owned = path_str.to_string();

        with_file_mutation_queue_key(&queue_target, |queue_key| async move {
            if cancel_inner.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }

            let current_target = crate::core::fs::resolve_write_target_checked(&full_path).await?;
            if !crate::core::fs::targets_match(&current_target, &inspected_target) {
                return Err(format!(
                    "Refusing to undo {}: target changed since it was inspected",
                    path_owned
                ));
            }

            if let Some(move_ep) = undo_store.top_move_endpoint_for_key(&queue_key) {
                let advice = match move_ep.state {
                    MoveTxState::Latest => {
                        "omit `path` or pass scope=\"last_tx\" to revert the move atomically"
                    }
                    MoveTxState::OlderActive => {
                        "newer edit transactions exist after this move; pass scope=\"last_tx\" repeatedly to revert newer edits first (LIFO) before reverting this move"
                    }
                    MoveTxState::Detached => {
                        "the move transaction is no longer in transaction history (it was evicted or invalidated); single-file undo cannot cross a rename boundary"
                    }
                };
                return Err(format!(
                    "Cannot single-file undo moved/renamed file {} ({} -> {}): {advice}",
                    path_owned,
                    move_ep.from_path.display(),
                    move_ep.to_path.display(),
                ));
            }

            let snapshot = undo_store
                .peek_stored_snapshot_with_key(&queue_key)
                .ok_or_else(|| {
                    format!(
                        "Undo is unavailable for {}: no previous edit snapshot was recorded (the file may be too large to snapshot)",
                        path_owned
                    )
                })?;

            match snapshot {
                StoredSnapshot::MoveEndpoint { .. } => Err(format!(
                    "Undo is unavailable for {}: top snapshot is a move endpoint",
                    path_owned
                )),
                StoredSnapshot::DidNotExist {
                    target: recorded_target,
                    post_hash,
                    ..
                } => {
                    if !crate::core::fs::targets_match(&current_target, &recorded_target) {
                        return Err(format!(
                            "Refusing to undo creation of {}: target changed since it was recorded",
                            path_owned
                        ));
                    }
                    match tokio::fs::metadata(&current_target).await {
                        Ok(meta) if meta.is_dir() => {
                            return Err(format!(
                                "Refusing to undo creation of {}: target is a directory",
                                path_owned
                            ));
                        }
                        Ok(meta) if !meta.file_type().is_file() => {
                            return Err(format!(
                                "Refusing to undo creation of {}: target is not a regular file",
                                path_owned
                            ));
                        }
                        Ok(_) => {
                            if !force {
                                let Some(expected) = post_hash else {
                                    return Err(format!(
                                        "Refusing to undo creation of {path_owned}: file exists on disk and no post-edit hash was recorded (pass force=true to delete)"
                                    ));
                                };
                                Self::verify_post_hash_bytes(
                                    &current_target,
                                    expected,
                                    force,
                                    &path_owned,
                                )
                                .await?;
                            }
                            remove_file_clearing_readonly_checked(&current_target)
                                .await
                                .map_err(|e| format!("Failed to remove {}: {}", path_owned, e))?;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(format!(
                                "Failed to stat {} for undo: {}",
                                path_owned, e
                            ));
                        }
                    }
                    undo_store.pop_snapshot_with_key(&queue_key);
                    crate::core::index::invalidate_workspace_index_for_path(&full_path);
                    crate::core::index::invalidate_workspace_index_for_path(&current_target);
                    Ok(AgentToolResult::text(format!(
                        "Reverted creation of {}: file deleted.",
                        path_owned
                    )))
                }
                StoredSnapshot::Existed {
                    bytes: original_bytes,
                    target: recorded_target,
                    permissions,
                    post_hash,
                    expected_deleted,
                    ..
                } => {
                    if !crate::core::fs::targets_match(&current_target, &recorded_target) {
                        return Err(format!(
                            "Refusing to undo {}: target changed since the edit was recorded",
                            path_owned
                        ));
                    }
                    let current_str = match tokio::fs::metadata(&current_target).await {
                        Ok(meta) if meta.is_dir() => {
                            return Err(format!(
                                "Refusing to undo {}: target is a directory",
                                path_owned
                            ));
                        }
                        Ok(meta) if !meta.file_type().is_file() => {
                            return Err(format!(
                                "Refusing to undo {}: target is not a regular file",
                                path_owned
                            ));
                        }
                        Ok(_) => {
                            if !force {
                                if expected_deleted {
                                    return Err(format!(
                                        "Refusing to undo deletion of {path_owned}: file exists on disk (pass force=true to overwrite)"
                                    ));
                                }
                                let Some(expected) = post_hash else {
                                    return Err(format!(
                                        "Refusing to undo {path_owned}: file exists on disk and no post-edit hash was recorded (pass force=true to overwrite)"
                                    ));
                                };
                                let bytes = read_file_bounded(
                                    &current_target,
                                    MAX_TOTAL_UNDO_BYTES as u64,
                                )
                                .await
                                .map_err(|e| {
                                    format!("Failed to read {path_owned} for undo: {e}")
                                })?;
                                match bytes {
                                    Some(b) if mehh_ai::sha256_bytes(&b) == expected => {
                                        if b.len() <= MAX_DIFF_INPUT_BYTES {
                                            String::from_utf8(b).ok()
                                        } else {
                                            None
                                        }
                                    }
                                    _ => {
                                        return Err(format!(
                                            "Refusing to undo {path_owned}: file changed since the edit was recorded (drift detected); pass force=true to undo anyway"
                                        ));
                                    }
                                }
                            } else {
                                let meta = tokio::fs::metadata(&current_target).await.ok();
                                if meta.is_some_and(|m| m.len() <= MAX_DIFF_INPUT_BYTES as u64) {
                                    read_file_bounded(&current_target, MAX_DIFF_INPUT_BYTES as u64)
                                        .await
                                        .ok()
                                        .flatten()
                                        .and_then(|b| String::from_utf8(b).ok())
                                } else {
                                    None
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            if !force && !expected_deleted {
                                if post_hash.is_some() {
                                    return Err(format!(
                                        "Refusing to undo {path_owned}: file was deleted externally since the edit (pass force=true to restore)"
                                    ));
                                }
                                return Err(format!(
                                    "Refusing to undo {path_owned}: file is missing on disk and no post-edit hash was recorded (pass force=true to restore)"
                                ));
                            }
                            None
                        }
                        Err(e) => {
                            return Err(format!(
                                "Failed to stat {} for undo: {}",
                                path_owned, e
                            ));
                        }
                    };

                    let mut rollback_log = Vec::new();
                    if let Err(err) =
                        create_parent_dirs_with_rollback(&inspected_target, &mut rollback_log).await
                    {
                        if let Some(rb_err) = run_rollback(rollback_log).await {
                            return Err(format!("{err}; rollback also failed: {rb_err}"));
                        }
                        return Err(err);
                    }

                    if cancel_inner.is_cancelled() {
                        let _ = run_rollback(rollback_log).await;
                        return Err("Tool execution cancelled".to_string());
                    }

                    if let Err(err) = atomic_write_checked_with_permissions(
                        &full_path,
                        &inspected_target,
                        &original_bytes,
                        permissions,
                    )
                    .await
                    {
                        if let Some(rb_err) = run_rollback(rollback_log).await {
                            return Err(format!("{err}; rollback also failed: {rb_err}"));
                        }
                        return Err(err);
                    }
                    undo_store.pop_snapshot_with_key(&queue_key);
                    crate::core::index::invalidate_workspace_index_for_path(&full_path);
                    crate::core::index::invalidate_workspace_index_for_path(&inspected_target);

                    let diff = if original_bytes.len() > MAX_DIFF_INPUT_BYTES {
                        format!(
                            "Restored {} bytes (diff omitted: exceeds 4 MiB limit)",
                            original_bytes.len()
                        )
                    } else if let Some(curr) = current_str {
                        let path_header = path_owned.clone();
                        tokio::task::spawn_blocking(move || {
                            let Ok(restored_str) = std::str::from_utf8(&original_bytes) else {
                                return "(binary content)".to_string();
                            };
                            let raw_diff =
                                similar::TextDiff::from_lines(curr.as_str(), restored_str)
                                    .unified_diff()
                                    .context_radius(3)
                                    .header(&path_header, &path_header)
                                    .to_string();
                            truncate_head(&raw_diff, MAX_DIFF_BYTES, "\n... [diff truncated]")
                        })
                        .await
                        .map_err(|e| format!("Undo diff task failed: {e}"))?
                    } else {
                        format!("Restored {} bytes", original_bytes.len())
                    };

                    let details = json!({
                        "path": path_owned,
                        "diff": diff,
                    });

                    Ok(AgentToolResult {
                        content: vec![ToolResultContentBlock::Text(TextContent {
                            text: format!("Successfully reverted {}.\n\n{}", path_owned, diff),
                            text_signature: None,
                        })],
                        details: Some(details),
                        ..Default::default()
                    })
                }
            }
        })
        .await
    }
}

#[async_trait]
impl AgentTool for UndoEditTool {
    fn name(&self) -> &str {
        "undo_edit"
    }

    fn description(&self) -> &str {
        "Revert the most recent edit, write, or apply_patch transaction (byte-accurate, preserving BOM and line endings). Pass 'path' to revert one file's latest change, or omit 'path' / pass scope='last_tx' to atomically revert the entire last transaction with SHA-256 drift protection."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to a specific file to revert (required when scope is 'file'). Omit to revert the last transaction."
                },
                "scope": {
                    "type": "string",
                    "enum": ["file", "last_tx"],
                    "description": "Revert scope: 'file' (reverts latest change to 'path') or 'last_tx' (reverts the most recent edit/write/apply_patch transaction). Defaults to 'file' when 'path' is provided, or 'last_tx' when omitted."
                },
                "force": {
                    "type": "boolean",
                    "description": "Applies to both scope='file' and scope='last_tx': overwrite or delete files even if they were modified externally since the recorded change."
                }
            }
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn input_examples(&self) -> Vec<serde_json::Value> {
        vec![
            json!({ "path": "src/lib.rs", "scope": "file" }),
            json!({ "scope": "last_tx" }),
        ]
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

        let path_arg = match params.get("path") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
            Some(_) => {
                return Err("Invalid parameter 'path': expected a non-empty string".to_string())
            }
        };

        let scope_arg = match params.get("scope") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if s == "file" => Some(UndoScope::File),
            Some(serde_json::Value::String(s)) if s == "last_tx" => Some(UndoScope::LastTx),
            Some(_) => {
                return Err("Invalid parameter 'scope': expected 'file' or 'last_tx'".to_string())
            }
        };

        let force = match params.get("force") {
            None | Some(serde_json::Value::Null) => false,
            Some(serde_json::Value::Bool(b)) => *b,
            Some(_) => return Err("Invalid parameter 'force': expected boolean".to_string()),
        };

        let effective_policy = context::effective_write_path_policy(
            &self.cwd,
            &self.path_policy,
            self.sandbox_config.as_ref(),
        )?;

        let res = match (path_arg, scope_arg) {
            (Some(_), Some(UndoScope::LastTx)) => Err(
                "Conflicting arguments: 'path' cannot be set when scope is 'last_tx'".to_string(),
            ),
            (None, Some(UndoScope::File)) => {
                Err("Missing required parameter 'path' when scope is 'file'".to_string())
            }
            (Some(p), None | Some(UndoScope::File)) => {
                self.execute_single_file(p, &effective_policy, &params, cancel, force)
                    .await
            }
            (None, None | Some(UndoScope::LastTx)) => {
                let inspected_targets = parse_inspected_targets(&params)?;
                let report = self
                    .undo_store
                    .undo_last_transaction_cancellable(
                        &effective_policy,
                        force,
                        inspected_targets.as_ref(),
                        &cancel,
                    )
                    .await?;
                let file_list: Vec<String> = report
                    .files_reverted
                    .iter()
                    .map(|p| context::display_relative_path(p, &self.cwd))
                    .collect();
                let header = format!(
                    "Reverted transaction #{} ({}): {} file(s).",
                    report.id,
                    report.summary,
                    report.files_reverted.len()
                );
                let text = if report.diff.is_empty() {
                    header
                } else {
                    format!("{header}\n\n{}", report.diff)
                };
                Ok(AgentToolResult {
                    content: vec![ToolResultContentBlock::Text(TextContent {
                        text,
                        text_signature: None,
                    })],
                    details: Some(json!({
                        "txId": report.id,
                        "summary": report.summary,
                        "files": file_list,
                        "diff": report.diff,
                    })),
                    ..Default::default()
                })
            }
        };
        if res.is_ok() {
            crate::core::index::invalidate_workspace_index_for_path(&self.cwd);
        }
        res
    }
}

#[cfg(test)]
mod tests;
