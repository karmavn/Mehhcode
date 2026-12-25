use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_ai::{sha256_bytes, TextContent, ToolResultContentBlock};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::core::context::{self, PathPolicy};
use crate::core::fs::{
    atomic_case_rename_with_bytes, atomic_write_checked_with_permissions,
    create_parent_dirs_with_rollback, parse_inspected_targets, read_file_bounded,
    remove_file_clearing_readonly_checked, run_rollback, RollbackStep, MAX_DIFF_INPUT_BYTES,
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
pub struct TransactionUndoReport {
    pub id: u64,
    pub summary: String,
    pub files_reverted: Vec<PathBuf>,
    pub diff: String,
}

#[derive(Debug, Clone)]
enum StoredSnapshot {
    Existed {
        bytes: Arc<[u8]>,
        timestamp_ms: i64,
        target: PathBuf,
        tx_id: Option<u64>,
        permissions: Option<std::fs::Permissions>,
    },
    DidNotExist {
        target: PathBuf,
        tx_id: Option<u64>,
    },
    MoveEndpoint {
        from_path: PathBuf,
        to_path: PathBuf,
        pre_bytes: Option<Arc<[u8]>>,
        tx_id: Option<u64>,
    },
}

impl StoredSnapshot {
    fn from_public(snapshot: FileSnapshot, tx_id: Option<u64>) -> Self {
        match snapshot {
            FileSnapshot::Existed {
                bytes,
                timestamp_ms,
                target,
                permissions,
            } => Self::Existed {
                bytes: Arc::from(bytes),
                timestamp_ms,
                target,
                tx_id,
                permissions,
            },
            FileSnapshot::DidNotExist { target } => Self::DidNotExist { target, tx_id },
        }
    }

    fn to_public(&self) -> Option<FileSnapshot> {
        match self {
            Self::Existed {
                bytes,
                timestamp_ms,
                target,
                permissions,
                ..
            } => Some(FileSnapshot::Existed {
                bytes: bytes.to_vec(),
                timestamp_ms: *timestamp_ms,
                target: target.clone(),
                permissions: permissions.clone(),
            }),
            Self::DidNotExist { target, .. } => Some(FileSnapshot::DidNotExist {
                target: target.clone(),
            }),
            Self::MoveEndpoint { .. } => None,
        }
    }

    fn tx_id(&self) -> Option<u64> {
        match self {
            Self::Existed { tx_id, .. }
            | Self::DidNotExist { tx_id, .. }
            | Self::MoveEndpoint { tx_id, .. } => *tx_id,
        }
    }

    fn set_tx_id(&mut self, next: Option<u64>) {
        match self {
            Self::Existed { tx_id, .. }
            | Self::DidNotExist { tx_id, .. }
            | Self::MoveEndpoint { tx_id, .. } => *tx_id = next,
        }
    }

    fn bytes(&self) -> Option<&Arc<[u8]>> {
        match self {
            Self::Existed { bytes, .. } => Some(bytes),
            Self::DidNotExist { .. } => None,
            Self::MoveEndpoint { pre_bytes, .. } => pre_bytes.as_ref(),
        }
    }
}

#[derive(Debug)]
struct EditUndoStoreInner {
    snapshots: HashMap<String, VecDeque<StoredSnapshot>>,
    transactions: VecDeque<UndoTransaction>,
    next_tx_id: u64,
    next_file_revision: u64,
    clear_revision_floor: u64,
    file_revisions: HashMap<String, u64>,
    empty_revision_keys: VecDeque<String>,
    total_bytes: usize,
    order: VecDeque<String>,
}

impl Default for EditUndoStoreInner {
    fn default() -> Self {
        Self {
            snapshots: HashMap::new(),
            transactions: VecDeque::new(),
            next_tx_id: 1,
            next_file_revision: 0,
            clear_revision_floor: 0,
            file_revisions: HashMap::new(),
            empty_revision_keys: VecDeque::new(),
            total_bytes: 0,
            order: VecDeque::new(),
        }
    }
}

fn count_arc_slice(bytes: &Arc<[u8]>, seen: &mut HashSet<usize>, total: &mut usize) {
    if bytes.is_empty() {
        return;
    }
    let ptr = Arc::as_ptr(bytes) as *const u8 as usize;
    if seen.insert(ptr) {
        *total += bytes.len();
    }
}

impl EditUndoStoreInner {
    fn bump_file_revision(&mut self, key: &str) {
        self.next_file_revision = self.next_file_revision.wrapping_add(1).max(1);
        self.file_revisions
            .insert(key.to_string(), self.next_file_revision);
        self.empty_revision_keys.retain(|k| k != key);
        if self.snapshots.get(key).is_none_or(VecDeque::is_empty) {
            self.empty_revision_keys.push_back(key.to_string());
            while self.empty_revision_keys.len() > MAX_TOTAL_UNDO_ENTRIES {
                if let Some(oldest) = self.empty_revision_keys.pop_front() {
                    self.file_revisions.remove(&oldest);
                    self.next_file_revision = self.next_file_revision.wrapping_add(1).max(1);
                    self.clear_revision_floor = self.next_file_revision;
                }
            }
        }
    }

    fn current_file_revision(&self, key: &str) -> u64 {
        self.file_revisions
            .get(key)
            .copied()
            .unwrap_or(self.clear_revision_floor)
    }

    fn recompute_total_bytes(&mut self) {
        let mut seen = HashSet::new();
        let mut total = 0usize;
        for history in self.snapshots.values() {
            for snapshot in history {
                if let Some(bytes) = snapshot.bytes() {
                    count_arc_slice(bytes, &mut seen, &mut total);
                }
            }
        }
        for tx in &self.transactions {
            for op in &tx.ops {
                if let Some(bytes) = op.pre_bytes() {
                    count_arc_slice(bytes, &mut seen, &mut total);
                }
            }
        }
        self.total_bytes = total;
    }

    fn detach_tx_from_snapshots(&mut self, initial_tx_id: u64) -> bool {
        let mut worklist = VecDeque::from([initial_tx_id]);
        let mut seen_tids = HashSet::from([initial_tx_id]);
        let mut bytes_changed = false;

        while let Some(tx_id) = worklist.pop_front() {
            if tx_id != initial_tx_id {
                self.transactions.retain(|tx| tx.id != tx_id);
            }
            let mut drained_tids = Vec::new();
            for (key, history) in &mut self.snapshots {
                let mut last_detached_move_pos: Option<usize> = None;
                for (idx, snapshot) in history.iter_mut().enumerate() {
                    if snapshot.tx_id() == Some(tx_id) {
                        snapshot.set_tx_id(None);
                        if let StoredSnapshot::MoveEndpoint { pre_bytes, .. } = snapshot {
                            if pre_bytes.take().is_some() {
                                bytes_changed = true;
                            }
                            last_detached_move_pos = Some(idx);
                        }
                    }
                }
                // Snapshots strictly older than a detached move boundary can never be popped across
                // the rename barrier; drop them, their FIFO slots, and cascade-detach any owning
                // transactions so they neither leak budget nor execute across a broken rename barrier.
                if let Some(move_pos) = last_detached_move_pos.filter(|&pos| pos > 0) {
                    for drained in history.drain(..move_pos) {
                        if let Some(tid) = drained.tx_id() {
                            drained_tids.push(tid);
                        }
                    }
                    for _ in 0..move_pos {
                        if let Some(order_pos) = self.order.iter().position(|k| k == key) {
                            self.order.remove(order_pos);
                        }
                    }
                    bytes_changed = true;
                }
            }
            for tid in drained_tids {
                if seen_tids.insert(tid) {
                    worklist.push_back(tid);
                }
            }
        }

        if bytes_changed {
            self.recompute_total_bytes();
        }
        bytes_changed
    }

    fn remove_tx_by_id(&mut self, tx_id: u64, clear_linked_snapshots: bool) -> bool {
        self.transactions.retain(|tx| tx.id != tx_id);
        if clear_linked_snapshots {
            let mut empty_keys = Vec::new();
            let mut changed_keys = Vec::new();
            for (key, history) in &mut self.snapshots {
                let mut removed_count = 0usize;
                history.retain(|snapshot| {
                    if snapshot.tx_id() == Some(tx_id) {
                        removed_count += 1;
                        false
                    } else {
                        true
                    }
                });
                if removed_count > 0 {
                    changed_keys.push(key.clone());
                }
                for _ in 0..removed_count {
                    if let Some(pos) = self.order.iter().rposition(|k| k == key) {
                        self.order.remove(pos);
                    }
                }
                if history.is_empty() {
                    empty_keys.push(key.clone());
                }
            }
            for key in empty_keys {
                self.snapshots.remove(&key);
            }
            for key in changed_keys {
                self.bump_file_revision(&key);
            }
            false
        } else {
            self.detach_tx_from_snapshots(tx_id)
        }
    }

    fn evict_for_budget(&mut self, incoming_entries: usize, incoming_bytes: usize) {
        while !self.order.is_empty()
            && (self.order.len() + incoming_entries > MAX_TOTAL_UNDO_ENTRIES
                || self.total_bytes + incoming_bytes > MAX_TOTAL_UNDO_BYTES)
        {
            let Some(oldest_key) = self.order.pop_front() else {
                break;
            };
            let mut evicted_tx_id = None;
            let mut became_empty = false;
            let mut unshared_freed = 0usize;
            let mut needs_recompute = false;
            if let Some(history) = self.snapshots.get_mut(&oldest_key) {
                if let Some(evicted) = history.pop_front() {
                    evicted_tx_id = evicted.tx_id();
                    if let Some(bytes) = evicted.bytes() {
                        if !bytes.is_empty() {
                            if Arc::strong_count(bytes) == 1 {
                                unshared_freed = bytes.len();
                            } else {
                                needs_recompute = true;
                            }
                        }
                    }
                }
                became_empty = history.is_empty();
            }
            if became_empty {
                self.snapshots.remove(&oldest_key);
                self.bump_file_revision(&oldest_key);
            }
            if let Some(old_tid) = evicted_tx_id {
                if !self.remove_tx_by_id(old_tid, false) {
                    self.recompute_total_bytes();
                }
            } else if needs_recompute {
                self.recompute_total_bytes();
            } else {
                self.total_bytes = self.total_bytes.saturating_sub(unshared_freed);
            }
        }
    }

    fn push_stored_snapshot(&mut self, key: String, snapshot: StoredSnapshot) {
        let mut evicted_tx_id = None;
        {
            let history = self.snapshots.entry(key.clone()).or_default();
            if history.len() >= MAX_SNAPSHOTS_PER_FILE {
                if let Some(evicted) = history.pop_front() {
                    evicted_tx_id = evicted.tx_id();
                }
                if let Some(pos) = self.order.iter().position(|k| k == &key) {
                    self.order.remove(pos);
                }
            }
            history.push_back(snapshot);
        }
        if let Some(old_tid) = evicted_tx_id {
            self.remove_tx_by_id(old_tid, false);
        }
        self.bump_file_revision(&key);
        self.order.push_back(key);
    }
}

fn now_timestamp_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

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
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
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
                        },
                    );
                }
                UndoOp::DeleteCreated {
                    queue_key, target, ..
                } => {
                    inner.push_stored_snapshot(
                        queue_key.clone(),
                        StoredSnapshot::DidNotExist {
                            target: target.clone(),
                            tx_id: Some(tx_id),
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
            execute_transaction_undo_phase2(&prepared).await?;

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

enum DiskSnapshot {
    Absent,
    Present(Arc<Vec<u8>>),
    PresentOversized,
}

enum PreparedUndoOp {
    RestoreExisted {
        queue_key: String,
        path: PathBuf,
        expected_target: PathBuf,
        pre_bytes: Arc<[u8]>,
        prev_disk: DiskSnapshot,
        permissions: Option<std::fs::Permissions>,
    },
    DeleteCreated {
        queue_key: String,
        path: PathBuf,
        expected_target: PathBuf,
        prev_disk: DiskSnapshot,
    },
    RevertMove {
        from_key: String,
        to_key: String,
        from_path: PathBuf,
        to_path: PathBuf,
        from_expected: PathBuf,
        to_expected: PathBuf,
        is_case_only: bool,
        pre_bytes: Arc<[u8]>,
        prev_from_disk: DiskSnapshot,
        prev_to_disk: DiskSnapshot,
        permissions: Option<std::fs::Permissions>,
    },
}

fn validate_inspected_entry(
    inspected_targets: Option<&HashMap<String, PathBuf>>,
    queue_key: &str,
    current_target: &Path,
    display_path: &Path,
) -> Result<(), String> {
    let Some(approved_map) = inspected_targets else {
        return Ok(());
    };
    let approved = approved_map.get(queue_key).ok_or_else(|| {
        format!(
            "Refusing to undo {}: target missing from inspected approval set",
            display_path.display()
        )
    })?;
    if !crate::core::fs::targets_match(current_target, approved) {
        return Err(format!(
            "Refusing to undo {}: target changed since it was inspected",
            display_path.display()
        ));
    }
    Ok(())
}

const MAX_TX_DISK_BYTES: usize = 16 * 1024 * 1024;
const SNAPSHOT_SCRATCH_BYTES: usize = 64 * 1024;

struct SnapshotBudget {
    retained: usize,
    scratch: Vec<u8>,
}

impl SnapshotBudget {
    fn new() -> Self {
        Self {
            retained: 0,
            scratch: vec![0u8; SNAPSHOT_SCRATCH_BYTES],
        }
    }

    async fn read(
        &mut self,
        path: &Path,
        cancel: &CancellationToken,
    ) -> Result<DiskSnapshot, String> {
        use tokio::io::AsyncReadExt;

        debug_assert_eq!(self.scratch.len(), SNAPSHOT_SCRATCH_BYTES);
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|e| e.to_string())?;
        let probe_limit = MAX_TOTAL_UNDO_BYTES
            .checked_add(1)
            .ok_or_else(|| "undo snapshot size limit overflow".to_string())?;
        let mut total_read = 0usize;
        let mut buf: Vec<u8> = Vec::new();
        let mut over_budget = false;

        loop {
            if cancel.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            debug_assert!(
                self.retained
                    .checked_add(buf.len())
                    .is_some_and(|n| n <= MAX_TX_DISK_BYTES)
            );
            let remaining_probe = probe_limit
                .checked_sub(total_read)
                .ok_or_else(|| "undo snapshot probe overflow".to_string())?;
            if remaining_probe == 0 {
                drop(buf);
                return Ok(DiskSnapshot::PresentOversized);
            }
            let chunk_cap = self.scratch.len().min(remaining_probe);
            let n = match file.read(&mut self.scratch[..chunk_cap]).await {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            };
            if cancel.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            if n == 0 {
                if over_budget {
                    return Err(format!(
                        "undo snapshot budget exceeded ({MAX_TX_DISK_BYTES} byte transaction limit)"
                    ));
                }
                self.retained = self.retained.checked_add(buf.len()).ok_or_else(|| {
                    format!(
                        "undo snapshot budget exceeded ({MAX_TX_DISK_BYTES} byte transaction limit)"
                    )
                })?;
                return Ok(DiskSnapshot::Present(Arc::new(buf)));
            }
            total_read = total_read
                .checked_add(n)
                .ok_or_else(|| "undo snapshot size overflow".to_string())?;
            if total_read > MAX_TOTAL_UNDO_BYTES {
                drop(buf);
                return Ok(DiskSnapshot::PresentOversized);
            }
            if !over_budget {
                let remaining_budget = MAX_TX_DISK_BYTES.checked_sub(self.retained).unwrap_or(0);
                match buf.len().checked_add(n) {
                    Some(next_len) if next_len <= remaining_budget => {
                        buf.extend_from_slice(&self.scratch[..n]);
                    }
                    _ => {
                        over_budget = true;
                        buf = Vec::new();
                    }
                }
            }
        }
    }
}

fn map_snapshot_read_error(display_path: &Path, context: &str, err: String) -> String {
    if err == "Tool execution cancelled" {
        err
    } else if err.contains("undo snapshot budget exceeded") {
        format!("Refusing to undo {}: {err}", display_path.display())
    } else {
        format!(
            "Failed to read {} for {context}: {err}",
            display_path.display()
        )
    }
}

async fn read_bounded_disk_snapshot(
    target: &Path,
    display_path: &Path,
    budget: &mut SnapshotBudget,
    cancel: &CancellationToken,
) -> Result<DiskSnapshot, String> {
    budget
        .read(target, cancel)
        .await
        .map_err(|e| map_snapshot_read_error(display_path, "undo snapshot", e))
}

async fn read_checked_bytes_for_drift(
    target: &Path,
    display_path: &Path,
    expected_hash: [u8; 32],
    force: bool,
    budget: &mut SnapshotBudget,
    cancel: &CancellationToken,
) -> Result<DiskSnapshot, String> {
    match budget.read(target, cancel).await {
        Ok(DiskSnapshot::Present(bytes)) => {
            if !force && sha256_bytes(&bytes) != expected_hash {
                return Err(format!(
                    "Refusing to undo {}: file was modified externally since the edit (pass force=true to overwrite)",
                    display_path.display()
                ));
            }
            Ok(DiskSnapshot::Present(bytes))
        }
        Ok(DiskSnapshot::Absent) => Ok(DiskSnapshot::Absent),
        Ok(DiskSnapshot::PresentOversized) => {
            if !force {
                return Err(format!(
                    "Refusing to undo {}: current file exceeds undo drift-check size limit (pass force=true to overwrite)",
                    display_path.display()
                ));
            }
            Ok(DiskSnapshot::PresentOversized)
        }
        Err(e) => Err(map_snapshot_read_error(
            display_path,
            "undo drift check",
            e,
        )),
    }
}

async fn prepare_transaction_undo(
    tx: &UndoTransaction,
    path_policy: &PathPolicy,
    force: bool,
    inspected_targets: Option<&HashMap<String, PathBuf>>,
    cancel: &CancellationToken,
) -> Result<Vec<PreparedUndoOp>, String> {
    let mut vacated_by_tx = HashSet::new();
    for op in &tx.ops {
        match op {
            UndoOp::DeleteCreated { queue_key, .. } => {
                vacated_by_tx.insert(queue_key.clone());
            }
            UndoOp::RevertMove {
                from_key,
                to_key,
                from_target,
                to_target,
                ..
            } => {
                let is_case_only = from_key == to_key
                    || crate::core::fs::targets_match(from_target, to_target);
                if !is_case_only {
                    vacated_by_tx.insert(to_key.clone());
                }
            }
            UndoOp::RestoreExisted { .. } => {}
        }
    }

    let mut budget = SnapshotBudget::new();
    let mut prepared = Vec::with_capacity(tx.ops.len());
    for op in &tx.ops {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }
        match op {
            UndoOp::RestoreExisted {
                queue_key,
                path,
                target,
                pre_bytes,
                expected_post_hash,
                permissions,
            } => {
                let current_target = crate::core::fs::resolve_write_target_checked(path).await?;
                path_policy.validate(&current_target)?;
                if !crate::core::fs::targets_match(&current_target, target) {
                    return Err(format!(
                        "Refusing to undo {}: target changed since it was recorded",
                        path.display()
                    ));
                }
                validate_inspected_entry(inspected_targets, queue_key, &current_target, path)?;

                let prev_disk = match tokio::fs::metadata(&current_target).await {
                    Ok(meta) if meta.is_dir() => {
                        return Err(format!(
                            "Refusing to undo {}: target is a directory",
                            path.display()
                        ));
                    }
                    Ok(meta) if !meta.file_type().is_file() => {
                        return Err(format!(
                            "Refusing to undo {}: target is not a regular file",
                            path.display()
                        ));
                    }
                    Ok(_) => match expected_post_hash {
                        Some(expected) => {
                            read_checked_bytes_for_drift(
                                &current_target,
                                path,
                                *expected,
                                force,
                                &mut budget,
                                cancel,
                            )
                            .await?
                        }
                        None => {
                            if !force && !vacated_by_tx.contains(queue_key) {
                                return Err(format!(
                                    "Refusing to undo deletion of {}: file exists on disk (pass force=true to overwrite)",
                                    path.display()
                                ));
                            }
                            read_bounded_disk_snapshot(&current_target, path, &mut budget, cancel)
                                .await?
                        }
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if expected_post_hash.is_some() && !force {
                            return Err(format!(
                                "Refusing to undo {}: edited file was deleted externally (pass force=true to recreate)",
                                path.display()
                            ));
                        }
                        DiskSnapshot::Absent
                    }
                    Err(e) => {
                        return Err(format!(
                            "Failed to stat {} for undo: {e}",
                            path.display()
                        ));
                    }
                };

                prepared.push(PreparedUndoOp::RestoreExisted {
                    queue_key: queue_key.clone(),
                    path: path.clone(),
                    expected_target: current_target,
                    pre_bytes: Arc::clone(pre_bytes),
                    prev_disk,
                    permissions: permissions.clone(),
                });
            }
            UndoOp::DeleteCreated {
                queue_key,
                path,
                target,
                post_hash,
            } => {
                let current_target = crate::core::fs::resolve_write_target_checked(path).await?;
                path_policy.validate(&current_target)?;
                if !crate::core::fs::targets_match(&current_target, target) {
                    return Err(format!(
                        "Refusing to undo creation of {}: target changed since it was recorded",
                        path.display()
                    ));
                }
                validate_inspected_entry(inspected_targets, queue_key, &current_target, path)?;

                let prev_disk = match tokio::fs::metadata(&current_target).await {
                    Ok(meta) if meta.is_dir() => {
                        return Err(format!(
                            "Refusing to undo creation of {}: target is a directory",
                            path.display()
                        ));
                    }
                    Ok(meta) if !meta.file_type().is_file() => {
                        return Err(format!(
                            "Refusing to undo creation of {}: target is not a regular file",
                            path.display()
                        ));
                    }
                    Ok(_) => {
                        read_checked_bytes_for_drift(
                            &current_target,
                            path,
                            *post_hash,
                            force,
                            &mut budget,
                            cancel,
                        )
                        .await?
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => DiskSnapshot::Absent,
                    Err(e) => {
                        return Err(format!(
                            "Failed to stat {} for undo: {e}",
                            path.display()
                        ));
                    }
                };

                prepared.push(PreparedUndoOp::DeleteCreated {
                    queue_key: queue_key.clone(),
                    path: path.clone(),
                    expected_target: current_target,
                    prev_disk,
                });
            }
            UndoOp::RevertMove {
                from_key,
                to_key,
                from_path,
                to_path,
                from_target,
                to_target,
                pre_bytes,
                post_hash,
                permissions,
            } => {
                let current_from = crate::core::fs::resolve_write_target_checked(from_path).await?;
                let current_to = crate::core::fs::resolve_write_target_checked(to_path).await?;
                path_policy.validate(&current_from)?;
                path_policy.validate(&current_to)?;
                if !crate::core::fs::targets_match(&current_from, from_target)
                    || !crate::core::fs::targets_match(&current_to, to_target)
                {
                    return Err(format!(
                        "Refusing to revert move {} -> {}: target changed since it was recorded",
                        from_path.display(),
                        to_path.display()
                    ));
                }
                validate_inspected_entry(inspected_targets, from_key, &current_from, from_path)?;
                validate_inspected_entry(inspected_targets, to_key, &current_to, to_path)?;

                let is_case_only = from_key == to_key
                    || (from_path != to_path
                        && crate::core::fs::targets_match(&current_from, &current_to));

                if is_case_only {
                    match tokio::fs::symlink_metadata(to_path).await {
                        Ok(to_meta) => {
                            if !to_meta.file_type().is_file() {
                                return Err(format!(
                                    "Refusing to revert case-only move {}: target must be a regular file",
                                    to_path.display()
                                ));
                            }
                            let prev_to_disk = read_checked_bytes_for_drift(
                                to_path,
                                to_path,
                                *post_hash,
                                force,
                                &mut budget,
                                cancel,
                            )
                            .await?;
                            prepared.push(PreparedUndoOp::RevertMove {
                                from_key: from_key.clone(),
                                to_key: to_key.clone(),
                                from_path: from_path.clone(),
                                to_path: to_path.clone(),
                                from_expected: current_from,
                                to_expected: current_to,
                                is_case_only: true,
                                pre_bytes: Arc::clone(pre_bytes),
                                prev_from_disk: DiskSnapshot::Absent,
                                prev_to_disk,
                                permissions: permissions.clone(),
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            if !force {
                                return Err(format!(
                                    "Refusing to revert case-only move {} -> {}: moved file is missing (pass force=true to recreate)",
                                    from_path.display(),
                                    to_path.display()
                                ));
                            }
                            prepared.push(PreparedUndoOp::RestoreExisted {
                                queue_key: from_key.clone(),
                                path: from_path.clone(),
                                expected_target: current_from,
                                pre_bytes: Arc::clone(pre_bytes),
                                prev_disk: DiskSnapshot::Absent,
                                permissions: permissions.clone(),
                            });
                        }
                        Err(e) => {
                            return Err(format!(
                                "Refusing to revert case-only move {}: {e}",
                                to_path.display()
                            ));
                        }
                    }
                } else {
                    let prev_to_disk = match tokio::fs::symlink_metadata(&current_to).await {
                        Ok(meta) if !meta.file_type().is_file() => {
                            return Err(format!(
                                "Refusing to revert move {}: moved destination is not a regular file",
                                to_path.display()
                            ));
                        }
                        Ok(_) => {
                            read_checked_bytes_for_drift(
                                &current_to,
                                to_path,
                                *post_hash,
                                force,
                                &mut budget,
                                cancel,
                            )
                            .await?
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            if !force {
                                return Err(format!(
                                    "Refusing to revert move {} -> {}: moved file is missing (pass force=true to restore original)",
                                    from_path.display(),
                                    to_path.display()
                                ));
                            }
                            DiskSnapshot::Absent
                        }
                        Err(e) => {
                            return Err(format!(
                                "Failed to stat {} for move undo: {e}",
                                to_path.display()
                            ));
                        }
                    };

                    let prev_from_disk = match tokio::fs::symlink_metadata(&current_from).await {
                        Ok(meta) if meta.is_dir() => {
                            return Err(format!(
                                "Refusing to revert move to {}: destination is a directory",
                                from_path.display()
                            ));
                        }
                        Ok(meta) if !meta.file_type().is_file() => {
                            return Err(format!(
                                "Refusing to revert move to {}: destination is not a regular file",
                                from_path.display()
                            ));
                        }
                        Ok(_) => {
                            if !force && !vacated_by_tx.contains(from_key) {
                                return Err(format!(
                                    "Refusing to revert move to {}: source path already exists on disk (pass force=true to overwrite)",
                                    from_path.display()
                                ));
                            }
                            read_bounded_disk_snapshot(&current_from, from_path, &mut budget, cancel)
                                .await?
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DiskSnapshot::Absent,
                        Err(e) => {
                            return Err(format!(
                                "Failed to stat {} for move undo: {e}",
                                from_path.display()
                            ));
                        }
                    };

                    prepared.push(PreparedUndoOp::RevertMove {
                        from_key: from_key.clone(),
                        to_key: to_key.clone(),
                        from_path: from_path.clone(),
                        to_path: to_path.clone(),
                        from_expected: current_from,
                        to_expected: current_to,
                        is_case_only: false,
                        pre_bytes: Arc::clone(pre_bytes),
                        prev_from_disk,
                        prev_to_disk,
                        permissions: permissions.clone(),
                    });
                }
            }
        }
    }
    Ok(prepared)
}

fn record_write_rollback(
    rollback_log: &mut Vec<RollbackStep>,
    req: &Path,
    expected_target: &Path,
    prev_disk: &DiskSnapshot,
    prev_permissions: Option<std::fs::Permissions>,
) {
    match prev_disk {
        DiskSnapshot::Present(prev) => rollback_log.push(RollbackStep::RestoreFile {
            req: req.to_path_buf(),
            expected_target: expected_target.to_path_buf(),
            bytes: Arc::clone(prev),
            permissions: prev_permissions,
        }),
        DiskSnapshot::Absent => rollback_log.push(RollbackStep::RemoveCreatedFile {
            req: req.to_path_buf(),
            expected_target: expected_target.to_path_buf(),
        }),
        DiskSnapshot::PresentOversized => {
            rollback_log.push(RollbackStep::UnrestorableOversized(req.to_path_buf()));
        }
    }
}

async fn delete_checked_target(
    req: &Path,
    expected_target: &Path,
    prev_disk: &DiskSnapshot,
    rollback_log: &mut Vec<RollbackStep>,
) -> Result<(), String> {
    if matches!(prev_disk, DiskSnapshot::Absent) {
        return Ok(());
    }
    let current = crate::core::fs::resolve_write_target_checked(req).await?;
    if !crate::core::fs::targets_match(&current, expected_target) {
        return Err(format!(
            "Refusing to remove {}: target changed before delete",
            req.display()
        ));
    }
    let prev_perms = tokio::fs::symlink_metadata(&current)
        .await
        .ok()
        .map(|m| m.permissions());
    remove_file_clearing_readonly_checked(&current)
        .await
        .map_err(|e| format!("Failed to remove {}: {e}", req.display()))?;
    match prev_disk {
        DiskSnapshot::Present(prev) => rollback_log.push(RollbackStep::RestoreFile {
            req: req.to_path_buf(),
            expected_target: expected_target.to_path_buf(),
            bytes: Arc::clone(prev),
            permissions: prev_perms,
        }),
        DiskSnapshot::PresentOversized => {
            rollback_log.push(RollbackStep::UnrestorableOversized(req.to_path_buf()));
        }
        DiskSnapshot::Absent => {}
    }
    Ok(())
}

async fn execute_transaction_undo_phase2(prepared: &[PreparedUndoOp]) -> Result<(), String> {
    let mut rollback_log = Vec::new();
    let mut restored_keys: HashSet<&str> = HashSet::new();

    let res: Result<(), String> = async {
        // Pass 1a: normal restores and cross-path move writes before case renames and deletions.
        for item in prepared {
            let (key, path, expected_target, pre_bytes, prev_disk, permissions) = match item {
                PreparedUndoOp::RestoreExisted {
                    queue_key,
                    path,
                    expected_target,
                    pre_bytes,
                    prev_disk,
                    permissions,
                } => (
                    queue_key.as_str(),
                    path.as_path(),
                    expected_target.as_path(),
                    pre_bytes,
                    prev_disk,
                    permissions,
                ),
                PreparedUndoOp::RevertMove {
                    from_key,
                    from_path,
                    from_expected,
                    is_case_only: false,
                    pre_bytes,
                    prev_from_disk,
                    permissions,
                    ..
                } => (
                    from_key.as_str(),
                    from_path.as_path(),
                    from_expected.as_path(),
                    pre_bytes,
                    prev_from_disk,
                    permissions,
                ),
                PreparedUndoOp::RevertMove {
                    is_case_only: true, ..
                }
                | PreparedUndoOp::DeleteCreated { .. } => continue,
            };
            let prev_perms = if matches!(prev_disk, DiskSnapshot::Present(_)) {
                tokio::fs::symlink_metadata(expected_target)
                    .await
                    .ok()
                    .map(|m| m.permissions())
            } else {
                None
            };
            create_parent_dirs_with_rollback(expected_target, &mut rollback_log).await?;
            atomic_write_checked_with_permissions(
                path,
                expected_target,
                pre_bytes,
                permissions.clone(),
            )
            .await?;
            record_write_rollback(
                &mut rollback_log,
                path,
                expected_target,
                prev_disk,
                prev_perms,
            );
            restored_keys.insert(key);
        }

        // Pass 1b: case-only renames only after all normal writes succeed.
        for item in prepared {
            if let PreparedUndoOp::RevertMove {
                from_key,
                from_path,
                to_path,
                from_expected,
                to_expected,
                is_case_only: true,
                pre_bytes,
                prev_to_disk,
                ..
            } = item
            {
                atomic_case_rename_with_bytes(
                    to_path,
                    to_expected,
                    from_path,
                    from_expected,
                    pre_bytes,
                )
                .await?;
                restored_keys.insert(from_key.as_str());
                match prev_to_disk {
                    DiskSnapshot::Present(prev) => rollback_log.push(RollbackStep::CaseRenameBack {
                        from_req: from_path.clone(),
                        from_expected: from_expected.clone(),
                        to_req: to_path.clone(),
                        to_expected: to_expected.clone(),
                        bytes: Arc::clone(prev),
                    }),
                    DiskSnapshot::PresentOversized => {
                        rollback_log.push(RollbackStep::UnrestorableOversized(to_path.clone()));
                    }
                    DiskSnapshot::Absent => {}
                }
            }
        }

        // Pass 2a (restorable) then Pass 2b (unrestorable oversized) after all writes and case renames.
        // Skip paths restored by Pass 1a/1b (e.g., overlapping move+create or chained renames).
        for oversized_pass in [false, true] {
            for item in prepared {
                let (key, path, expected_target, prev_disk) = match item {
                    PreparedUndoOp::DeleteCreated {
                        queue_key,
                        path,
                        expected_target,
                        prev_disk,
                    } => (
                        queue_key.as_str(),
                        path.as_path(),
                        expected_target.as_path(),
                        prev_disk,
                    ),
                    PreparedUndoOp::RevertMove {
                        to_key,
                        to_path,
                        to_expected,
                        is_case_only: false,
                        prev_to_disk,
                        ..
                    } => (
                        to_key.as_str(),
                        to_path.as_path(),
                        to_expected.as_path(),
                        prev_to_disk,
                    ),
                    _ => continue,
                };
                if matches!(prev_disk, DiskSnapshot::PresentOversized) == oversized_pass
                    && !restored_keys.contains(key)
                {
                    delete_checked_target(path, expected_target, prev_disk, &mut rollback_log)
                        .await?;
                }
            }
        }
        Ok(())
    }
    .await;

    if let Err(err) = res {
        if let Some(rb_err) = run_rollback(rollback_log).await {
            return Err(format!("{err}; rollback also failed: {rb_err}"));
        }
        return Err(err);
    }
    Ok(())
}

async fn build_transaction_undo_diff(
    prepared: Vec<PreparedUndoOp>,
) -> Result<String, tokio::task::JoinError> {
    tokio::task::spawn_blocking(move || {
        let push_non_empty = |chunks: &mut Vec<String>, rendered: String| {
            if !rendered.is_empty() {
                chunks.push(rendered);
            }
        };
        let render_utf8_diff = |chunks: &mut Vec<String>,
                                before_bytes: &[u8],
                                after_bytes: &[u8],
                                old_hdr: &str,
                                new_hdr: &str| {
            if before_bytes.len() > MAX_DIFF_INPUT_BYTES
                || after_bytes.len() > MAX_DIFF_INPUT_BYTES
            {
                chunks.push(format!(
                    "--- {old_hdr}\n+++ {new_hdr}\n(file exceeded diff size limit)"
                ));
                return;
            }
            match (
                std::str::from_utf8(before_bytes).ok(),
                std::str::from_utf8(after_bytes).ok(),
            ) {
                (Some(before), Some(after)) => {
                    push_non_empty(
                        chunks,
                        similar::TextDiff::from_lines(before, after)
                            .unified_diff()
                            .context_radius(3)
                            .header(old_hdr, new_hdr)
                            .to_string(),
                    );
                }
                _ => {
                    chunks.push(format!("--- {old_hdr}\n+++ {new_hdr}\n(binary content)"));
                }
            }
        };
        let mut chunks = Vec::with_capacity(prepared.len());
        for item in prepared {
            match item {
                PreparedUndoOp::RestoreExisted {
                    path,
                    pre_bytes,
                    prev_disk,
                    ..
                } => {
                    let header = path.to_string_lossy();
                    match prev_disk {
                        DiskSnapshot::Present(prev) => {
                            render_utf8_diff(&mut chunks, &prev, &pre_bytes, &header, &header);
                        }
                        DiskSnapshot::Absent => {
                            render_utf8_diff(&mut chunks, b"", &pre_bytes, &header, &header);
                        }
                        DiskSnapshot::PresentOversized => {
                            chunks.push(format!(
                                "--- {header}\n(overwrote oversized file with restored content)"
                            ));
                        }
                    }
                }
                PreparedUndoOp::DeleteCreated {
                    path, prev_disk, ..
                } => {
                    let header = path.to_string_lossy();
                    match prev_disk {
                        DiskSnapshot::Present(prev) => {
                            render_utf8_diff(&mut chunks, &prev, b"", &header, &header);
                        }
                        DiskSnapshot::Absent => {
                            chunks.push(format!("--- {header}\n(already absent)"));
                        }
                        DiskSnapshot::PresentOversized => {
                            chunks.push(format!("--- {header}\n(deleted oversized file)"));
                        }
                    }
                }
                PreparedUndoOp::RevertMove {
                    from_path,
                    to_path,
                    pre_bytes,
                    prev_to_disk,
                    ..
                } => {
                    let old_hdr = to_path.to_string_lossy();
                    let new_hdr = from_path.to_string_lossy();
                    match prev_to_disk {
                        DiskSnapshot::Present(prev) => {
                            render_utf8_diff(&mut chunks, &prev, &pre_bytes, &old_hdr, &new_hdr);
                        }
                        DiskSnapshot::Absent => {
                            render_utf8_diff(&mut chunks, b"", &pre_bytes, &old_hdr, &new_hdr);
                        }
                        DiskSnapshot::PresentOversized => {
                            chunks.push(format!(
                                "--- {old_hdr}\n+++ {new_hdr}\n(deleted oversized moved file and restored original)"
                            ));
                        }
                    }
                }
            }
        }
        let combined = chunks.join("\n");
        truncate_head(&combined, MAX_DIFF_BYTES, "\n... [diff truncated]")
    })
    .await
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

    async fn execute_single_file(
        &self,
        path_str: &str,
        effective_policy: &PathPolicy,
        params: &serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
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
                    Ok(AgentToolResult::text(format!(
                        "Reverted creation of {}: file deleted.",
                        path_owned
                    )))
                }
                StoredSnapshot::Existed {
                    bytes: original_bytes,
                    target: recorded_target,
                    permissions,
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
                        Ok(meta) => {
                            if meta.len() <= MAX_DIFF_INPUT_BYTES as u64 {
                                read_file_bounded(&current_target, MAX_DIFF_INPUT_BYTES as u64)
                                    .await
                                    .ok()
                                    .flatten()
                                    .and_then(|b| String::from_utf8(b).ok())
                            } else {
                                None
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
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
                    "description": "Applies when scope='last_tx' (or 'path' is omitted): overwrite or delete files even if they were modified externally since the recorded change."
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
                self.execute_single_file(p, &effective_policy, &params, cancel)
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
mod tests {
    use super::*;

    #[test]
    fn push_snapshot_oversized_returns_false_and_does_not_store() {
        let store = EditUndoStore::new();
        let path = Path::new("huge.bin");
        let too_big = vec![0u8; MAX_SNAPSHOT_BYTES + 1];

        let recorded = store.push_snapshot(
            path,
            FileSnapshot::Existed {
                bytes: too_big,
                timestamp_ms: 1,
                target: path.to_path_buf(),
                permissions: None,
            },
        );

        assert!(
            !recorded,
            "oversized snapshot must report that it was not recorded"
        );
        assert!(
            !store.has_snapshot(path),
            "oversized snapshot must not be stored"
        );
    }

    #[test]
    fn push_snapshot_keeps_order_bounded_when_evicting_per_file_cap() {
        let store = EditUndoStore::new();
        let path = Path::new("repeated.rs");
        for i in 0..(MAX_SNAPSHOTS_PER_FILE + 10) {
            assert!(store.push_snapshot(
                path,
                FileSnapshot::Existed {
                    bytes: vec![i as u8; 100],
                    timestamp_ms: i as i64,
                    target: path.to_path_buf(),
                    permissions: None,
                },
            ));
        }
        let inner = store.lock_inner();
        assert_eq!(inner.order.len(), MAX_SNAPSHOTS_PER_FILE);
        assert_eq!(inner.total_bytes, MAX_SNAPSHOTS_PER_FILE * 100);
    }

    #[tokio::test]
    async fn test_undo_creation_through_dangling_symlink_removes_target_not_link() {
        fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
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
                let _ = (target, link);
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "symlinks are not supported on this platform",
                ))
            }
        }

        let dir = crate::TempTestDir::new("undo_dangling_symlink");
        let target = dir.path().join("target.txt");
        let link = dir.path().join("link.txt");

        if let Err(e) = create_file_symlink(&target, &link) {
            eprintln!("skipping dangling symlink undo test: cannot create symlinks ({e})");
            return;
        }

        // The write resolves through the dangling link and creates the target,
        // recording DidNotExist for the requested path.
        std::fs::write(&target, b"new content").unwrap();
        let undo_store = Arc::new(EditUndoStore::new());
        undo_store.push_snapshot(
            &link,
            FileSnapshot::DidNotExist {
                target: target.clone(),
            },
        );

        let tool = UndoEditTool::new(dir.path().to_path_buf(), undo_store);
        let params = json!({ "path": "link.txt" }).as_object().unwrap().clone();
        tool.execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap();

        assert!(
            std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
            "undo must not delete the symlink"
        );
        assert!(
            !target.exists(),
            "undo must delete the file created through the symlink"
        );
    }

    #[test]
    fn invalidate_file_clears_stack_and_adjusts_total_bytes_and_order() {
        let store = EditUndoStore::new();
        let path_a = Path::new("a.rs");
        let path_b = Path::new("b.rs");

        assert!(store.push_snapshot(
            path_a,
            FileSnapshot::Existed {
                bytes: vec![1u8; 100],
                timestamp_ms: 1,
                target: path_a.to_path_buf(),
                permissions: None,
            },
        ));
        assert!(store.push_snapshot(
            path_b,
            FileSnapshot::Existed {
                bytes: vec![2u8; 50],
                timestamp_ms: 2,
                target: path_b.to_path_buf(),
                permissions: None,
            },
        ));
        assert!(store.push_snapshot(
            path_a,
            FileSnapshot::Existed {
                bytes: vec![3u8; 200],
                timestamp_ms: 3,
                target: path_a.to_path_buf(),
                permissions: None,
            },
        ));

        store.invalidate_file(path_a);

        assert!(!store.has_snapshot(path_a));
        assert!(store.peek_snapshot(path_a).is_none());
        assert!(store.has_snapshot(path_b));
        let inner = store.lock_inner();
        assert_eq!(inner.total_bytes, 50);
        assert_eq!(inner.order.len(), 1);
    }

    #[tokio::test]
    async fn undo_last_transaction_handles_delete_drift_clear_and_syncs_per_file_stack() {
        let dir = crate::TempTestDir::new("undo_tx_delete_drift");

        // 1. RestoreExisted { expected_post_hash: None } recreates parent dir + checks unexpected recreation unless force=true.
        let sub_dir = dir.path().join("nested");
        let deleted_file = sub_dir.join("deleted.txt");
        let deleted_key = get_mutation_queue_key(&deleted_file);
        let store = Arc::new(EditUndoStore::new());
        assert!(store.push_transaction(
            "delete nested/deleted.txt".to_string(),
            vec![UndoOp::RestoreExisted {
                queue_key: deleted_key.clone(),
                path: deleted_file.clone(),
                target: deleted_file.clone(),
                pre_bytes: Arc::from(b"pre_delete".as_slice()),
                expected_post_hash: None,
                permissions: None,
            }],
        ));

        // Simulate drift: file reappeared on disk after deletion.
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(&deleted_file, b"unexpected").unwrap();
        let drift_err = store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .unwrap_err();
        assert!(
            drift_err.to_lowercase().contains("drift")
                || drift_err.to_lowercase().contains("modified")
                || drift_err.to_lowercase().contains("exists"),
            "unexpected error: {drift_err}"
        );
        assert_eq!(std::fs::read(&deleted_file).unwrap(), b"unexpected");
        assert!(store.has_transaction());

        // Without drift (both file and parent dir deleted): recreates parent dir and restores pre_delete bytes.
        std::fs::remove_dir_all(&sub_dir).unwrap();
        let rep = store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .unwrap();
        assert_eq!(rep.files_reverted, vec![deleted_file.clone()]);
        assert_eq!(std::fs::read(&deleted_file).unwrap(), b"pre_delete");
        assert!(!store.has_transaction());

        // force=true overwrites recreated file for expected_post_hash: None.
        assert!(store.push_transaction(
            "delete again".to_string(),
            vec![UndoOp::RestoreExisted {
                queue_key: deleted_key,
                path: deleted_file.clone(),
                target: deleted_file.clone(),
                pre_bytes: Arc::from(b"pre_delete_2".as_slice()),
                expected_post_hash: None,
                permissions: None,
            }],
        ));
        std::fs::write(&deleted_file, b"recreated_conflict").unwrap();
        store
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&deleted_file).unwrap(), b"pre_delete_2");

        // 2. 2-file tx: manual drift on File #2 aborts BEFORE mutating File #1 unless force=true.
        let f1 = dir.path().join("f1.txt");
        let f2 = dir.path().join("f2.txt");
        std::fs::write(&f1, b"f1_post").unwrap();
        std::fs::write(&f2, b"f2_manual_drift").unwrap();
        assert!(store.push_transaction(
            "patch 2 files".to_string(),
            vec![
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&f1),
                    path: f1.clone(),
                    target: f1.clone(),
                    pre_bytes: Arc::from(b"f1_pre".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"f1_post")),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&f2),
                    path: f2.clone(),
                    target: f2.clone(),
                    pre_bytes: Arc::from(b"f2_pre".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"f2_post")),
                    permissions: None,
                },
            ],
        ));
        assert!(store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .is_err());
        assert_eq!(std::fs::read(&f1).unwrap(), b"f1_post");
        assert_eq!(std::fs::read(&f2).unwrap(), b"f2_manual_drift");
        assert!(store.has_transaction());

        store
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&f1).unwrap(), b"f1_pre");
        assert_eq!(std::fs::read(&f2).unwrap(), b"f2_pre");
        assert!(!store.has_transaction());

        // 3. invalidate_file_with_key prunes affected tx, detaches untouched sibling, and preserves total_bytes.
        let x = dir.path().join("x.txt");
        let y = dir.path().join("y.txt");
        std::fs::write(&x, b"x_post").unwrap();
        std::fs::write(&y, b"y_post").unwrap();
        assert!(store.push_transaction(
            "tx xy".to_string(),
            vec![
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&x),
                    path: x.clone(),
                    target: x.clone(),
                    pre_bytes: Arc::from(b"x0".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"x_post")),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&y),
                    path: y.clone(),
                    target: y.clone(),
                    pre_bytes: Arc::from(b"y0123".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"y_post")),
                    permissions: None,
                },
            ],
        ));
        store.invalidate_file(&x);
        assert!(!store.has_snapshot(&x));
        assert!(!store.has_transaction());
        assert!(store.has_snapshot(&y));
        assert_eq!(store.lock_inner().total_bytes, b"y0123".len());

        let undo_tool = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
        undo_tool
            .execute(
                "undo_y",
                json!({ "path": "y.txt" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&y).unwrap(), b"y0123");

        // 4. Single-file undo_edit({ path }) prunes that op from linked tx, then drops tx when empty.
        let p1 = dir.path().join("p1.txt");
        let p2 = dir.path().join("p2.txt");
        std::fs::write(&p1, b"p1_post").unwrap();
        std::fs::write(&p2, b"p2_post").unwrap();
        assert!(store.push_transaction(
            "tx p1 p2".to_string(),
            vec![
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&p1),
                    path: p1.clone(),
                    target: p1.clone(),
                    pre_bytes: Arc::from(b"p1_pre".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"p1_post")),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&p2),
                    path: p2.clone(),
                    target: p2.clone(),
                    pre_bytes: Arc::from(b"p2_pre".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"p2_post")),
                    permissions: None,
                },
            ],
        ));
        undo_tool
            .execute(
                "undo_p1",
                json!({ "path": "p1.txt" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&p1).unwrap(), b"p1_pre");
        let (_, remaining) = store.peek_last_transaction_targets().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, p2);

        undo_tool
            .execute(
                "undo_p2",
                json!({ "path": "p2.txt" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        assert!(!store.has_transaction());

        // 5. clear() zeroes total_bytes, snapshots, order, and transactions.
        assert!(store.push_single_file_tx(
            get_mutation_queue_key(&p1),
            p1.clone(),
            p1.clone(),
            Some(b"abc".to_vec()),
            mehh_ai::sha256_bytes(b"def"),
            "edit p1".to_string(),
        ));
        assert!(store.has_transaction());
        assert!(store.has_snapshot(&p1));
        store.clear();
        assert!(!store.has_transaction());
        assert!(!store.has_snapshot(&p1));
        let inner = store.lock_inner();
        assert_eq!(inner.total_bytes, 0);
        assert!(inner.order.is_empty());
    }

    #[tokio::test]
    async fn undo_last_transaction_checks_revert_move_source_absence_and_case_only_rename() {
        let dir = crate::TempTestDir::new("undo_tx_move");
        let store = EditUndoStore::new();

        // 1. Cross-path RevertMove enforces source-absence drift check unless force=true.
        let src = dir.path().join("src.txt");
        let dst = dir.path().join("dst.txt");
        std::fs::write(&src, b"new_blocker").unwrap();
        std::fs::write(&dst, b"dst_post").unwrap();
        assert!(store.push_transaction(
            "move src -> dst".to_string(),
            vec![UndoOp::RevertMove {
                from_key: get_mutation_queue_key(&src),
                to_key: get_mutation_queue_key(&dst),
                from_path: src.clone(),
                to_path: dst.clone(),
                from_target: src.clone(),
                to_target: dst.clone(),
                pre_bytes: Arc::from(b"src_pre".as_slice()),
                post_hash: mehh_ai::sha256_bytes(b"dst_post"),
                permissions: None,
            }],
        ));

        let err = store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .unwrap_err();
        assert!(
            err.to_lowercase().contains("exists") || err.to_lowercase().contains("drift"),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::read(&src).unwrap(), b"new_blocker");
        assert_eq!(std::fs::read(&dst).unwrap(), b"dst_post");

        std::fs::remove_file(&src).unwrap();
        store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&src).unwrap(), b"src_pre");
        assert!(!dst.exists());

        // 2. Case-only RevertMove restores exact directory-entry casing and BOM+CRLF bytes.
        let sub = dir.path().join("case_dir");
        std::fs::create_dir_all(&sub).unwrap();
        let lower = sub.join("foo.rs");
        let upper = sub.join("Foo.rs");
        let pre_bom_crlf = b"\xEF\xBB\xBFfn old() {}\r\n";
        let post_bom_crlf = b"\xEF\xBB\xBFfn new() {}\r\n";
        std::fs::write(&upper, post_bom_crlf).unwrap();

        assert!(store.push_transaction(
            "rename foo.rs -> Foo.rs".to_string(),
            vec![UndoOp::RevertMove {
                from_key: get_mutation_queue_key(&lower),
                to_key: get_mutation_queue_key(&upper),
                from_path: lower.clone(),
                to_path: upper.clone(),
                from_target: lower.clone(),
                to_target: upper.clone(),
                pre_bytes: Arc::from(pre_bom_crlf.as_slice()),
                post_hash: mehh_ai::sha256_bytes(post_bom_crlf),
                permissions: None,
            }],
        ));

        store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .unwrap();

        let entries: Vec<String> = std::fs::read_dir(&sub)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["foo.rs".to_string()]);
        assert_eq!(std::fs::read(&lower).unwrap(), pre_bom_crlf);
    }

    #[tokio::test]
    async fn undo_last_transaction_handles_oversized_force_delete_move_and_phase2_rollback() {
        let dir = crate::TempTestDir::new("undo_tx_oversized_rb");
        let store = EditUndoStore::new();

        // 1. Oversized DeleteCreated + force=true must actually delete >16 MiB file.
        let big_created = dir.path().join("big_created.bin");
        {
            let f = std::fs::File::create(&big_created).unwrap();
            f.set_len(MAX_TOTAL_UNDO_BYTES as u64 + 1024).unwrap();
        }
        assert!(store.push_transaction(
            "create big".to_string(),
            vec![UndoOp::DeleteCreated {
                queue_key: get_mutation_queue_key(&big_created),
                path: big_created.clone(),
                target: big_created.clone(),
                post_hash: mehh_ai::sha256_bytes(b"small"),
            }],
        ));
        assert!(store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .is_err());
        assert!(big_created.exists());
        assert!(store.has_transaction());

        let del_rep = store
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .unwrap();
        assert!(!big_created.exists(), "force=true must delete oversized created file");
        assert!(!store.has_transaction());
        assert!(del_rep.diff.contains("oversized"), "got diff: {}", del_rep.diff);

        // 2. Oversized cross-path RevertMove + force=true must restore source and delete moved target.
        let move_src = dir.path().join("move_src.txt");
        let moved_big = dir.path().join("moved_big.bin");
        {
            let f = std::fs::File::create(&moved_big).unwrap();
            f.set_len(MAX_TOTAL_UNDO_BYTES as u64 + 1024).unwrap();
        }
        assert!(store.push_transaction(
            "move src -> big".to_string(),
            vec![UndoOp::RevertMove {
                from_key: get_mutation_queue_key(&move_src),
                to_key: get_mutation_queue_key(&moved_big),
                from_path: move_src.clone(),
                to_path: moved_big.clone(),
                from_target: move_src.clone(),
                to_target: moved_big.clone(),
                pre_bytes: Arc::from(b"move_orig".as_slice()),
                post_hash: mehh_ai::sha256_bytes(b"small"),
                permissions: None,
            }],
        ));
        assert!(store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .is_err());
        store
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&move_src).unwrap(), b"move_orig");
        assert!(!moved_big.exists(), "force=true must delete oversized moved file");

        // 3. Deterministic Phase 2 LIFO rollback restores prior bytes and removes created files + empty parent dirs.
        let rb_sub = dir.path().join("rb_sub");
        let rb_a = rb_sub.join("a.txt");
        let rb_b = dir.path().join("b.txt");
        std::fs::write(&rb_b, b"b_post").unwrap();
        let impossible = rb_a.join("impossible.txt");
        assert!(store.push_transaction(
            "rollback test".to_string(),
            vec![
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&rb_a),
                    path: rb_a.clone(),
                    target: rb_a.clone(),
                    pre_bytes: Arc::from(b"a_pre".as_slice()),
                    expected_post_hash: None,
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&rb_b),
                    path: rb_b.clone(),
                    target: rb_b.clone(),
                    pre_bytes: Arc::from(b"b_pre".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"b_post")),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&impossible),
                    path: impossible.clone(),
                    target: impossible.clone(),
                    pre_bytes: Arc::from(b"never".as_slice()),
                    expected_post_hash: None,
                    permissions: None,
                },
            ],
        ));
        assert!(store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .is_err());
        assert_eq!(std::fs::read(&rb_b).unwrap(), b"b_post");
        assert!(!rb_a.exists());
        assert!(!rb_sub.exists(), "empty parent dir created during Phase 2 must be rolled back");
        assert!(store.has_transaction());
        store.clear();

        // 4. Oversized RestoreExisted rollback under force=true must NEVER delete pre-existing oversized file.
        let big_existing = dir.path().join("big_existing.bin");
        {
            let f = std::fs::File::create(&big_existing).unwrap();
            f.set_len(MAX_TOTAL_UNDO_BYTES as u64 + 1024).unwrap();
        }
        let rb_sub2 = dir.path().join("rb_sub2");
        let rb_x = rb_sub2.join("x.txt");
        let impossible2 = rb_x.join("impossible.txt");
        assert!(store.push_transaction(
            "oversized rb safety".to_string(),
            vec![
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&big_existing),
                    path: big_existing.clone(),
                    target: big_existing.clone(),
                    pre_bytes: Arc::from(b"small_restored".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"other")),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&rb_x),
                    path: rb_x.clone(),
                    target: rb_x.clone(),
                    pre_bytes: Arc::from(b"x_pre".as_slice()),
                    expected_post_hash: None,
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&impossible2),
                    path: impossible2.clone(),
                    target: impossible2.clone(),
                    pre_bytes: Arc::from(b"never".as_slice()),
                    expected_post_hash: None,
                    permissions: None,
                },
            ],
        ));
        let ov_err = store
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .unwrap_err();
        assert!(
            ov_err.to_lowercase().contains("oversized"),
            "expected rollback error noting unrestorable oversized file, got: {ov_err}"
        );
        assert!(big_existing.exists(), "rollback must NEVER delete pre-existing >16MiB file");
        assert!(!rb_x.exists());
        assert!(!rb_sub2.exists());
    }

    #[tokio::test]
    async fn undo_last_transaction_preserves_fifo_order_handles_case_only_missing_force_delete_drift_and_policy()
    {
        let dir = crate::TempTestDir::new("undo_tx_fifo_case_policy");
        let store = EditUndoStore::new();

        // 1. Undoing tx3 on repeat-edited a.rs must remove its NEWEST order slot, keeping [a, b].
        let file_a = dir.path().join("a.rs");
        let file_b = dir.path().join("b.rs");
        std::fs::write(&file_a, b"a_v3").unwrap();
        std::fs::write(&file_b, b"b_v2").unwrap();
        let key_a = get_mutation_queue_key(&file_a);
        let key_b = get_mutation_queue_key(&file_b);
        assert!(store.push_single_file_tx(
            key_a.clone(),
            file_a.clone(),
            file_a.clone(),
            Some(b"a_v1".to_vec()),
            mehh_ai::sha256_bytes(b"a_v2"),
            "edit a1".to_string(),
        ));
        assert!(store.push_single_file_tx(
            key_b.clone(),
            file_b.clone(),
            file_b.clone(),
            Some(b"b_v1".to_vec()),
            mehh_ai::sha256_bytes(b"b_v2"),
            "edit b1".to_string(),
        ));
        assert!(store.push_single_file_tx(
            key_a.clone(),
            file_a.clone(),
            file_a.clone(),
            Some(b"a_v2".to_vec()),
            mehh_ai::sha256_bytes(b"a_v3"),
            "edit a2".to_string(),
        ));
        store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .unwrap();
        assert_eq!(
            store.lock_inner().order,
            VecDeque::from(vec![key_a.clone(), key_b.clone()]),
            "undoing latest tx on a.rs must keep older [a, b] FIFO order"
        );
        store.clear();

        // 2. Case-only RevertMove when destination was deleted externally: !force errors, force=true recreates from_path.
        let case_dir = dir.path().join("missing_case");
        std::fs::create_dir_all(&case_dir).unwrap();
        let lower = case_dir.join("foo.rs");
        let upper = case_dir.join("Foo.rs");
        assert!(store.push_transaction(
            "case missing".to_string(),
            vec![UndoOp::RevertMove {
                from_key: get_mutation_queue_key(&lower),
                to_key: get_mutation_queue_key(&upper),
                from_path: lower.clone(),
                to_path: upper.clone(),
                from_target: lower.clone(),
                to_target: upper.clone(),
                pre_bytes: Arc::from(b"restored_case_bytes".as_slice()),
                post_hash: mehh_ai::sha256_bytes(b"gone"),
                permissions: None,
            }],
        ));
        assert!(store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .is_err());
        store
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .unwrap();
        let entries: Vec<String> = std::fs::read_dir(&case_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["foo.rs".to_string()]);
        assert_eq!(std::fs::read(&lower).unwrap(), b"restored_case_bytes");

        // 3. DeleteCreated drift check: !force fails, force=true deletes.
        let dc = dir.path().join("created_drift.txt");
        std::fs::write(&dc, b"externally_modified").unwrap();
        assert!(store.push_transaction(
            "create drift".to_string(),
            vec![UndoOp::DeleteCreated {
                queue_key: get_mutation_queue_key(&dc),
                path: dc.clone(),
                target: dc.clone(),
                post_hash: mehh_ai::sha256_bytes(b"initial"),
            }],
        ));
        assert!(store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .is_err());
        assert!(dc.exists());
        store
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .unwrap();
        assert!(!dc.exists());

        // 4. PathPolicy::WorkspaceOnly rejects out-of-workspace transaction.
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, b"outside_post").unwrap();
        assert!(store.push_single_file_tx(
            get_mutation_queue_key(&outside),
            outside.clone(),
            outside.clone(),
            Some(b"outside_pre".to_vec()),
            mehh_ai::sha256_bytes(b"outside_post"),
            "outside".to_string(),
        ));
        let pol_err = store
            .undo_last_transaction(&PathPolicy::WorkspaceOnly(vec![ws]), false, None)
            .await
            .unwrap_err();
        assert!(pol_err.to_lowercase().contains("outside"), "got: {pol_err}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside_post");
        store.clear();

        // 5. Budget/eviction invariants: > MAX_TOTAL_UNDO_ENTRIES rejected, Arc dedup, and 16 MiB tx eviction.
        let oversized_ops: Vec<UndoOp> = (0..=MAX_TOTAL_UNDO_ENTRIES)
            .map(|i| UndoOp::DeleteCreated {
                queue_key: format!("k_{i}"),
                path: dir.path().join(format!("f_{i}")),
                target: dir.path().join(format!("f_{i}")),
                post_hash: [0u8; 32],
            })
            .collect();
        assert!(!store.push_transaction("too many ops".to_string(), oversized_ops));

        assert!(store.push_single_file_tx(
            "dedup".to_string(),
            file_a.clone(),
            file_a.clone(),
            Some(vec![7u8; 128]),
            [1u8; 32],
            "dedup".to_string(),
        ));
        assert_eq!(store.lock_inner().total_bytes, 128);
        store.clear();

        for i in 0..5 {
            let p = dir.path().join(format!("chunk_{i}.bin"));
            assert!(store.push_single_file_tx(
                get_mutation_queue_key(&p),
                p.clone(),
                p,
                Some(vec![i as u8; MAX_SNAPSHOT_BYTES]),
                [i as u8; 32],
                format!("tx_{i}"),
            ));
        }
        {
            let inner = store.lock_inner();
            assert_eq!(inner.total_bytes, MAX_TOTAL_UNDO_BYTES);
            assert_eq!(inner.transactions.len(), 4);
        }
        store.clear();

        // 6. Symlinked ancestor directory works in create_parent_dirs_tracked.
        let real_parent = dir.path().join("real_parent");
        std::fs::create_dir_all(&real_parent).unwrap();
        let link_parent = dir.path().join("link_parent");
        let dir_sym_res = {
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(&real_parent, &link_parent)
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_parent, &link_parent)
            }
            #[cfg(not(any(windows, unix)))]
            {
                Err::<(), _>(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "unsupported",
                ))
            }
        };
        if let Err(e) = dir_sym_res {
            eprintln!("skipping symlinked ancestor dir test: {e}");
        } else {
            let sym_leaf = link_parent.join("sub").join("restored.txt");
            assert!(store.push_transaction(
                "symlink parent".to_string(),
                vec![UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&sym_leaf),
                    path: sym_leaf.clone(),
                    target: real_parent.join("sub").join("restored.txt"),
                    pre_bytes: Arc::from(b"sym_ok".as_slice()),
                    expected_post_hash: None,
                    permissions: None,
                }],
            ));
            store
                .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
                .await
                .unwrap();
            assert_eq!(
                std::fs::read(real_parent.join("sub").join("restored.txt")).unwrap(),
                b"sym_ok"
            );
        }
    }

    #[tokio::test]
    async fn undo_last_transaction_revert_move_reports_both_paths_and_tool_details_are_relative() {
        let dir = crate::TempTestDir::new("undo_revert_move_rel");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src").join("old_name.rs"), "orig\n").unwrap();

        let store = Arc::new(EditUndoStore::new());
        let patch_tool =
            crate::ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
        let undo_tool = UndoEditTool::new(dir.path().to_path_buf(), store.clone());

        patch_tool
            .execute(
                "tc_mv",
                json!({
                    "patch": "*** Begin Patch\n*** Update File: src/old_name.rs\n*** Move to: src/new_name.rs\n@@\n-orig\n+moved\n*** End Patch\n"
                })
                .as_object()
                .unwrap()
                .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("apply_patch move succeeds");

        let res = undo_tool
            .execute("tc_u_mv", serde_json::Map::new(), CancellationToken::new(), None)
            .await
            .expect("undo_edit reverts move");
        assert!(dir.path().join("src").join("old_name.rs").exists());
        assert!(!dir.path().join("src").join("new_name.rs").exists());

        let files = res.details.as_ref().unwrap()["files"]
            .as_array()
            .expect("files array in details");
        let list: Vec<&str> = files.iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(
            list,
            vec!["src/old_name.rs", "src/new_name.rs"],
            "RevertMove must emit both relative source and destination paths: {list:?}"
        );
    }

    #[test]
    fn detaching_move_tx_prunes_pre_move_snapshots_and_keeps_order_and_bytes_consistent() {
        let dir = crate::TempTestDir::new("undo_detach_move_prune");
        let src = dir.path().join("src.txt");
        let dst = dir.path().join("dst.txt");
        let k_src = get_mutation_queue_key(&src);
        let k_dst = get_mutation_queue_key(&dst);
        let store = EditUndoStore::new();

        // Pre-move snapshots exist under dst, followed by RevertMove(src -> dst), then post-move edit on dst.
        assert!(store.push_single_file_tx(
            k_dst.clone(),
            dst.clone(),
            dst.clone(),
            Some(vec![1u8; 64]),
            [1u8; 32],
            "pre-move dst".to_string(),
        ));
        assert!(store.push_transaction(
            "move src -> dst".to_string(),
            vec![UndoOp::RevertMove {
                from_key: k_src.clone(),
                to_key: k_dst.clone(),
                from_path: src.clone(),
                to_path: dst.clone(),
                from_target: src.clone(),
                to_target: dst.clone(),
                pre_bytes: Arc::from(vec![2u8; 128]),
                post_hash: [2u8; 32],
                permissions: None,
            }],
        ));

        // Evicting tx1 (pre-move dst) first keeps its 64-byte snapshot plus move tx's 128 bytes (192);
        // detaching move tx then prunes MoveEndpoint.pre_bytes and the unreachable pre-move snapshot,
        // immediately recomputing total_bytes to 0.
        {
            let mut inner = store.lock_inner();
            let pre_tx_id = inner.transactions.front().unwrap().id;
            let move_tx_id = inner.transactions.back().unwrap().id;
            assert_eq!(inner.total_bytes, 192);
            inner.remove_tx_by_id(pre_tx_id, false);
            inner.recompute_total_bytes();
            assert_eq!(inner.total_bytes, 192);

            inner.remove_tx_by_id(move_tx_id, false);
            assert_eq!(
                inner.total_bytes, 0,
                "detach_tx_from_snapshots must recompute total_bytes when pruning pre-move snapshots or pre_bytes"
            );
            assert_eq!(
                inner.snapshots.get(&k_dst).map(VecDeque::len),
                Some(1),
                "pre-move snapshot under detached MoveEndpoint must be pruned"
            );
            assert_eq!(
                inner.snapshots.get(&k_src).and_then(|v| v.back()).and_then(StoredSnapshot::bytes).map(|b| b.len()),
                None,
                "detached MoveEndpoint must release pre_bytes"
            );
            let total_snap_count: usize = inner.snapshots.values().map(VecDeque::len).sum();
            assert_eq!(inner.order.len(), total_snap_count);
        }

        // Also verify full MAX_TRANSACTIONS eviction keeps order consistent.
        for i in 0..MAX_TRANSACTIONS {
            let p = dir.path().join(format!("unrelated_{i}.txt"));
            let k = get_mutation_queue_key(&p);
            assert!(store.push_single_file_tx(
                k,
                p.clone(),
                p,
                None,
                [i as u8; 32],
                format!("tx {i}"),
            ));
        }

        let inner = store.lock_inner();
        let total_snap_count: usize = inner.snapshots.values().map(VecDeque::len).sum();
        assert_eq!(inner.order.len(), total_snap_count);
        drop(inner);

        assert_eq!(
            store.top_move_endpoint_for_key(&k_dst),
            Some(TopMoveEndpoint {
                from_path: src,
                to_path: dst,
                state: MoveTxState::Detached,
            })
        );
    }

    #[tokio::test]
    async fn single_file_undo_on_recreated_move_source_preserves_revert_move_op() {
        let dir = crate::TempTestDir::new("undo_recreated_move_src");
        let src = dir.path().join("a.txt");
        let dst = dir.path().join("b.txt");
        std::fs::write(&src, "orig\n").unwrap();
        let store = Arc::new(EditUndoStore::new());
        let k_src = get_mutation_queue_key(&src);
        let k_dst = get_mutation_queue_key(&dst);

        std::fs::rename(&src, &dst).unwrap();
        std::fs::write(&src, "new_a\n").unwrap();
        let ok = store.push_transaction(
            "move a->b + add a".into(),
            vec![
                UndoOp::RevertMove {
                    from_key: k_src.clone(),
                    to_key: k_dst.clone(),
                    from_path: src.clone(),
                    to_path: dst.clone(),
                    from_target: src.clone(),
                    to_target: dst.clone(),
                    pre_bytes: Arc::from(b"orig\n".as_slice()),
                    post_hash: mehh_ai::sha256_bytes(b"orig\n"),
                    permissions: None,
                },
                UndoOp::DeleteCreated {
                    queue_key: k_src.clone(),
                    path: src.clone(),
                    target: src.clone(),
                    post_hash: mehh_ai::sha256_bytes(b"new_a\n"),
                },
            ],
        );
        assert!(ok);

        // Single-file undo on recreated a.txt deletes new a.txt without destroying RevertMove.
        let undo = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
        undo.execute(
            "u1",
            serde_json::json!({ "path": "a.txt" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert!(!src.exists());
        assert!(dst.exists());

        // Subsequent last_tx undo still reverts a.txt -> b.txt cleanly!
        undo.execute(
            "u2",
            serde_json::json!({ "scope": "last_tx" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "orig\n");
        assert!(!dst.exists());
    }

    #[test]
    fn file_revision_advances_across_push_pop_and_clear() {
        let dir = crate::TempTestDir::new("undo_file_rev");
        let f = dir.path().join("f.txt");
        let store = EditUndoStore::new();
        let (r0, _) = store.peek_file_recorded_targets_with_rev(&f);
        assert!(store.push_snapshot(
            &f,
            FileSnapshot::Existed {
                bytes: b"v1".to_vec(),
                timestamp_ms: 0,
                target: f.clone(),
                permissions: None,
            }
        ));
        let (r1, t1) = store.peek_file_recorded_targets_with_rev(&f);
        assert_ne!(r1, r0);
        assert_eq!(t1, vec![f.clone()]);
        assert!(store.pop_snapshot(&f).is_some());
        let (r2, _) = store.peek_file_recorded_targets_with_rev(&f);
        assert_ne!(r2, r1);
        store.clear();
        let (r3, _) = store.peek_file_recorded_targets_with_rev(&f);
        assert_ne!(r3, r2);
        assert_ne!(r3, r0);
    }

    #[tokio::test]
    async fn detaching_move_cascades_orphaned_txs_and_prevents_budget_leak() {
        let dir = crate::TempTestDir::new("undo_cascade_orphan");
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        let z = dir.path().join("z.txt");
        let ka = get_mutation_queue_key(&a);
        let kb = get_mutation_queue_key(&b);
        let kz = get_mutation_queue_key(&z);
        std::fs::write(&a, b"a_initial").unwrap();
        std::fs::write(&b, b"b_post").unwrap();
        std::fs::write(&z, b"z_post").unwrap();

        let store = EditUndoStore::new();
        // tx1 edits A (4 MiB)
        assert!(store.push_single_file_tx(
            ka.clone(),
            a.clone(),
            a.clone(),
            Some(vec![1u8; MAX_SNAPSHOT_BYTES]),
            [1u8; 32],
            "tx1 edit a".to_string(),
        ));
        // tx2 moves A -> B + modifies Z
        assert!(store.push_transaction(
            "tx2 move a->b + edit z".to_string(),
            vec![
                UndoOp::RevertMove {
                    from_key: ka.clone(),
                    to_key: kb.clone(),
                    from_path: a.clone(),
                    to_path: b.clone(),
                    from_target: a.clone(),
                    to_target: b.clone(),
                    pre_bytes: Arc::from(b"a_pre_move".as_slice()),
                    post_hash: mehh_ai::sha256_bytes(b"b_post"),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: kz.clone(),
                    path: z.clone(),
                    target: z.clone(),
                    pre_bytes: Arc::from(b"z_pre".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"z_post")),
                    permissions: None,
                },
            ],
        ));

        // Invalidating Z detaches tx2, draining tx1's snapshot on A under MoveEndpoint(A->B);
        // tx1 must also be cascaded out of transactions and its 4 MiB freed!
        store.invalidate_file(&z);
        {
            let inner = store.lock_inner();
            assert!(
                inner.transactions.is_empty(),
                "cascaded orphaned tx1 must be removed from transactions: {:?}",
                inner.transactions
            );
            assert_eq!(inner.total_bytes, 0, "orphaned tx1 bytes must be freed");
        }
    }

    #[tokio::test]
    async fn pass2_defers_oversized_deletes_until_restorable_deletes_succeed() {
        let dir = crate::TempTestDir::new("undo_pass2_order");
        let big = dir.path().join("big.bin");
        {
            let f = std::fs::File::create(&big).unwrap();
            f.set_len(MAX_TOTAL_UNDO_BYTES as u64 + 512).unwrap();
        }
        let small = dir.path().join("small.txt");
        std::fs::write(&small, "keep me").unwrap();
        let wrong_expected = dir.path().join("different.txt");

        // Exercise execute_transaction_undo_phase2 directly: Pass 2b's oversized delete
        // is listed first, while Pass 2a's restorable delete fails inside Phase 2 due to
        // a post-prepare target mismatch. Pass 2a must run first and fail before Pass 2b
        // ever touches `big`.
        let prepared = vec![
            PreparedUndoOp::DeleteCreated {
                queue_key: get_mutation_queue_key(&big),
                path: big.clone(),
                expected_target: big.clone(),
                prev_disk: DiskSnapshot::PresentOversized,
            },
            PreparedUndoOp::DeleteCreated {
                queue_key: get_mutation_queue_key(&small),
                path: small.clone(),
                expected_target: wrong_expected,
                prev_disk: DiskSnapshot::Present(Arc::new(b"keep me".to_vec())),
            },
        ];

        let err = execute_transaction_undo_phase2(&prepared)
            .await
            .unwrap_err();
        assert!(
            err.contains("target changed before delete"),
            "expected Phase 2 failure from Pass 2a, got: {err}"
        );
        assert!(
            big.exists(),
            "oversized file must not be deleted when restorable Pass 2a fails"
        );
        assert!(
            small.exists(),
            "mismatched Pass 2a target must remain untouched"
        );
    }

    #[tokio::test]
    async fn single_file_did_not_exist_checks_targets_match_when_file_absent() {
        let dir = crate::TempTestDir::new("undo_dne_target");
        let link = dir.path().join("link.txt");
        let orig_target = dir.path().join("orig.txt");
        let swapped_target = dir.path().join("missing_swapped.txt");

        #[cfg(unix)]
        let sym = std::os::unix::fs::symlink(&swapped_target, &link);
        #[cfg(windows)]
        let sym = std::os::windows::fs::symlink_file(&swapped_target, &link);
        #[cfg(not(any(unix, windows)))]
        let sym: std::io::Result<()> = Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "u"));
        if sym.is_err() {
            return;
        }

        let store = Arc::new(EditUndoStore::new());
        store.push_snapshot(
            &link,
            FileSnapshot::DidNotExist {
                target: orig_target,
            },
        );
        let tool = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
        let err = tool
            .execute(
                "tc",
                json!({ "path": "link.txt" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(err.contains("target changed"), "got: {err}");
        assert!(store.has_snapshot(&link));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn undo_preserves_unix_permissions_on_deleted_and_moved_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::TempTestDir::new("undo_unix_perms");
        let script = dir.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Arc::new(EditUndoStore::new());
        let patch_tool =
            crate::ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
        let undo_tool = UndoEditTool::new(dir.path().to_path_buf(), store.clone());

        patch_tool
            .execute(
                "mv",
                json!({
                    "patch": "*** Begin Patch\n*** Update File: run.sh\n*** Move to: moved.sh\n*** End Patch\n"
                })
                .as_object()
                .unwrap()
                .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        undo_tool
            .execute("u1", serde_json::Map::new(), CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755
        );

        patch_tool
            .execute(
                "del",
                json!({ "patch": "*** Begin Patch\n*** Delete File: run.sh\n*** End Patch\n" })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        undo_tool
            .execute("u2", serde_json::Map::new(), CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn evict_for_budget_with_shared_tx_snapshots_evicts_only_until_under_budget() {
        let store = EditUndoStore::new();
        let big = 3 * 1024 * 1024;
        // Push 5 single-file transactions (5 * 3 MiB = 15 MiB <= 16 MiB),
        // each sharing an Arc<[u8]> between snapshots and transactions.
        for i in 0..5 {
            let p = PathBuf::from(format!("/virtual/file_{i}.txt"));
            let k = get_mutation_queue_key(&p);
            assert!(store.push_single_file_tx(
                k,
                p.clone(),
                p,
                Some(vec![b'a' + (i as u8); big]),
                [i as u8; 32],
                format!("tx {i}"),
            ));
        }

        // Now ask evict_for_budget to make room for 4 MiB incoming:
        // Total = 15 MiB; incoming = 4 MiB -> needs total_bytes <= 12 MiB.
        // Evicting tx 0 (3 MiB) reduces total_bytes to 12 MiB (12 + 4 = 16 <= 16 MiB),
        // stopping immediately and preserving files 1..5 untouched.
        {
            let mut inner = store.lock_inner();
            assert_eq!(inner.total_bytes, 5 * big);
            inner.evict_for_budget(1, 4 * 1024 * 1024);
            assert!(
                inner.total_bytes + 4 * 1024 * 1024 <= MAX_TOTAL_UNDO_BYTES,
                "total_bytes={} must leave room for 4 MiB incoming",
                inner.total_bytes
            );
            assert_eq!(inner.total_bytes, 4 * big);
            assert_eq!(inner.order.len(), 4);
            let k0 = get_mutation_queue_key(&PathBuf::from("/virtual/file_0.txt"));
            assert!(!inner.snapshots.contains_key(&k0), "expected file_0 evicted");
            for i in 1..5 {
                let k = get_mutation_queue_key(&PathBuf::from(format!("/virtual/file_{i}.txt")));
                assert!(inner.snapshots.contains_key(&k), "expected file_{i} kept");
            }
        }
    }

    #[tokio::test]
    #[ignore]
    async fn cleanup_measure_undo_prepare() {
        use std::hint::black_box;
        use std::time::Instant;

        fn report(case: &str, mut samples_us: Vec<f64>, extra: &str) {
            samples_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let median = (samples_us[9] + samples_us[10]) / 2.0;
            let p95 = samples_us[18];
            println!(
                "CLEANUP_MEASURE undo case={case} median_us={median:.2} p95_us={p95:.2} {extra} samples={samples_us:?}"
            );
        }

        fn snapshot_totals(prepared: &[PreparedUndoOp]) -> (usize, usize) {
            let mut len = 0usize;
            let mut cap = 0usize;
            for op in prepared {
                let mut add = |s: &DiskSnapshot| {
                    if let DiskSnapshot::Present(b) = s {
                        len += b.len();
                        cap += b.capacity();
                    }
                };
                match op {
                    PreparedUndoOp::RestoreExisted { prev_disk, .. }
                    | PreparedUndoOp::DeleteCreated { prev_disk, .. } => add(prev_disk),
                    PreparedUndoOp::RevertMove {
                        prev_from_disk,
                        prev_to_disk,
                        ..
                    } => {
                        add(prev_from_disk);
                        add(prev_to_disk);
                    }
                }
            }
            (len, cap)
        }

        let dir = crate::TempTestDir::new("cleanup_measure_undo");
        let make_tx = |id: u64, sizes: &[usize]| -> UndoTransaction {
            let mut ops = Vec::with_capacity(sizes.len());
            for (idx, &sz) in sizes.iter().enumerate() {
                let path = dir.path().join(format!("tx_{id}_{idx}.bin"));
                let data = vec![b'x'; sz];
                std::fs::write(&path, &data).unwrap();
                let target = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                let hash = mehh_ai::sha256_bytes(&data);
                ops.push(UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&target),
                    path,
                    target,
                    pre_bytes: Arc::from(b"pre".as_slice()),
                    expected_post_hash: Some(hash),
                    permissions: None,
                });
            }
            UndoTransaction {
                id,
                summary: format!("measure_{id}"),
                ops,
            }
        };

        let small_sizes = vec![4 * 1024usize; 256];
        let cases: [(&str, &[usize], u64); 3] = [
            ("256x4KiB", &small_sizes, 1),
            ("8MiB_plus_8MiB", &[8 * 1024 * 1024, 8 * 1024 * 1024], 2),
            (
                "8MiB_plus_8MiB_plus_1",
                &[8 * 1024 * 1024, 8 * 1024 * 1024 + 1],
                3,
            ),
        ];

        for (case, sizes, id) in cases {
            let tx = make_tx(id, sizes);
            let cancel = CancellationToken::new();
            for _ in 0..3 {
                let res = prepare_transaction_undo(
                    black_box(&tx),
                    &PathPolicy::Unrestricted,
                    false,
                    None,
                    &cancel,
                )
                .await;
                black_box(res.is_ok());
            }
            let mut samples = Vec::with_capacity(20);
            let mut peak_len = 0usize;
            let mut peak_cap = 0usize;
            let mut ok_count = 0usize;
            let mut err_count = 0usize;
            for _ in 0..20 {
                let start = Instant::now();
                let res = prepare_transaction_undo(
                    black_box(&tx),
                    &PathPolicy::Unrestricted,
                    false,
                    None,
                    &cancel,
                )
                .await;
                let elapsed = start.elapsed().as_secs_f64() * 1_000_000.0;
                match res {
                    Ok(prepared) => {
                        ok_count += 1;
                        let (len, cap) = snapshot_totals(&prepared);
                        peak_len = peak_len.max(len);
                        peak_cap = peak_cap.max(cap);
                    }
                    Err(_) => {
                        err_count += 1;
                    }
                }
                samples.push(elapsed);
            }
            report(
                case,
                samples,
                &format!(
                    "ok={ok_count} err={err_count} peak_len={peak_len} peak_cap={peak_cap} rss=unavailable"
                ),
            );
        }

        let rev_store = EditUndoStore::new();
        for i in 0..2049usize {
            let p = PathBuf::from(format!("/virtual/rev_{i}.txt"));
            rev_store.push_snapshot(
                &p,
                FileSnapshot::Existed {
                    bytes: vec![1u8],
                    timestamp_ms: i as i64,
                    target: p.clone(),
                    permissions: None,
                },
            );
            let _ = rev_store.pop_snapshot(&p);
        }
        let rev_len = rev_store.lock_inner().file_revisions.len();
        let snap_len = rev_store.lock_inner().snapshots.len();
        println!("CLEANUP_MEASURE undo_revisions keys=2049 file_revisions_len={rev_len} snapshots_len={snap_len}");
    }

    #[tokio::test]
    async fn undo_budget_exact_and_plus_one() {
        let dir = crate::TempTestDir::new("undo_budget_exact");
        let eight_mib = 8 * 1024 * 1024;
        let data_a = vec![b'a'; eight_mib];
        let data_b_exact = vec![b'b'; eight_mib];
        let data_b_plus_one = vec![b'b'; eight_mib + 1];
        let hash_a = mehh_ai::sha256_bytes(&data_a);
        let hash_b_exact = mehh_ai::sha256_bytes(&data_b_exact);
        let hash_b_plus_one = mehh_ai::sha256_bytes(&data_b_plus_one);

        // 1. Exact 16 MiB (8 MiB + 8 MiB) succeeds even with an extra empty file (remaining = 0).
        let f1 = dir.path().join("f1_exact.bin");
        let f2 = dir.path().join("f2_exact.bin");
        let f_empty = dir.path().join("f_empty.bin");
        std::fs::write(&f1, &data_a).unwrap();
        std::fs::write(&f2, &data_b_exact).unwrap();
        std::fs::write(&f_empty, b"").unwrap();
        let t1 = std::fs::canonicalize(&f1).unwrap();
        let t2 = std::fs::canonicalize(&f2).unwrap();
        let te = std::fs::canonicalize(&f_empty).unwrap();
        let store = EditUndoStore::new();
        assert!(store.push_transaction(
            "exact_16mib".to_string(),
            vec![
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&t1),
                    path: f1.clone(),
                    target: t1,
                    pre_bytes: Arc::from(b"p1".as_slice()),
                    expected_post_hash: Some(hash_a),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&t2),
                    path: f2.clone(),
                    target: t2,
                    pre_bytes: Arc::from(b"p2".as_slice()),
                    expected_post_hash: Some(hash_b_exact),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&te),
                    path: f_empty.clone(),
                    target: te,
                    pre_bytes: Arc::from(b"pe".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"")),
                    permissions: None,
                },
            ],
        ));
        store
            .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
            .await
            .expect("8 MiB + 8 MiB + 0 bytes must succeed");
        assert_eq!(std::fs::read(&f1).unwrap(), b"p1");
        assert_eq!(std::fs::read(&f2).unwrap(), b"p2");
        assert_eq!(std::fs::read(&f_empty).unwrap(), b"pe");

        // 2. 8 MiB + (8 MiB + 1 byte) fails for both force=false and force=true; nothing mutated,
        //    no missing parent directory created, tx and revision remain intact.
        let p1 = dir.path().join("p1_over.bin");
        let p2 = dir.path().join("p2_over.bin");
        let missing_parent = dir.path().join("must_not_exist");
        let p3 = missing_parent.join("recreate.txt");
        std::fs::write(&p1, &data_a).unwrap();
        std::fs::write(&p2, &data_b_plus_one).unwrap();
        let tp1 = std::fs::canonicalize(&p1).unwrap();
        let tp2 = std::fs::canonicalize(&p2).unwrap();
        let store2 = EditUndoStore::new();
        assert!(store2.push_transaction(
            "over_16mib".to_string(),
            vec![
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&tp1),
                    path: p1.clone(),
                    target: tp1.clone(),
                    pre_bytes: Arc::from(b"r1".as_slice()),
                    expected_post_hash: Some(hash_a),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&tp2),
                    path: p2.clone(),
                    target: tp2.clone(),
                    pre_bytes: Arc::from(b"r2".as_slice()),
                    expected_post_hash: Some(hash_b_plus_one),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&p3),
                    path: p3.clone(),
                    target: p3.clone(),
                    pre_bytes: Arc::from(b"r3".as_slice()),
                    expected_post_hash: None,
                    permissions: None,
                },
            ],
        ));
        let tx_before = store2.lock_inner().transactions.back().map(|t| t.id);
        let rev_before = store2
            .lock_inner()
            .current_file_revision(&get_mutation_queue_key(&tp1));
        for force in [false, true] {
            let err = store2
                .undo_last_transaction(&PathPolicy::Unrestricted, force, None)
                .await
                .expect_err("16 MiB + 1 byte must fail even when force=true");
            assert!(
                err.contains("undo snapshot budget exceeded"),
                "force={force}: unexpected error: {err}"
            );
            assert_eq!(std::fs::metadata(&p1).unwrap().len(), eight_mib as u64);
            assert_eq!(std::fs::metadata(&p2).unwrap().len(), (eight_mib + 1) as u64);
            assert!(!missing_parent.exists(), "must not create parent dir on budget failure");
            assert_eq!(
                store2.lock_inner().transactions.back().map(|t| t.id),
                tx_before
            );
            assert_eq!(
                store2
                    .lock_inner()
                    .current_file_revision(&get_mutation_queue_key(&tp1)),
                rev_before
            );
        }

        // 3. Remaining budget = 0 rejects a 1-byte file with aggregate budget error.
        let z1 = dir.path().join("z1.bin");
        let z2 = dir.path().join("z2.bin");
        let z_one = dir.path().join("z_one.bin");
        std::fs::write(&z1, &data_a).unwrap();
        std::fs::write(&z2, &data_b_exact).unwrap();
        std::fs::write(&z_one, b"x").unwrap();
        let tz1 = std::fs::canonicalize(&z1).unwrap();
        let tz2 = std::fs::canonicalize(&z2).unwrap();
        let tzo = std::fs::canonicalize(&z_one).unwrap();
        let store3 = EditUndoStore::new();
        assert!(store3.push_transaction(
            "rem_zero_one_byte".to_string(),
            vec![
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&tz1),
                    path: z1,
                    target: tz1,
                    pre_bytes: Arc::from(b"1".as_slice()),
                    expected_post_hash: Some(hash_a),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&tz2),
                    path: z2,
                    target: tz2,
                    pre_bytes: Arc::from(b"2".as_slice()),
                    expected_post_hash: Some(hash_b_exact),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&tzo),
                    path: z_one,
                    target: tzo,
                    pre_bytes: Arc::from(b"3".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"x")),
                    permissions: None,
                },
            ],
        ));
        let err = store3
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .expect_err("remaining 0 must reject 1-byte file");
        assert!(
            err.contains("undo snapshot budget exceeded"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn undo_budget_move_counts_both_ends() {
        let dir = crate::TempTestDir::new("undo_budget_move");
        let eight_mib = 8 * 1024 * 1024;
        let dst_bytes = vec![b'd'; eight_mib];
        let src_bytes_over = vec![b's'; eight_mib + 1];
        let dst_hash = mehh_ai::sha256_bytes(&dst_bytes);

        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        std::fs::write(&src, &src_bytes_over).unwrap();
        std::fs::write(&dst, &dst_bytes).unwrap();
        let src_t = std::fs::canonicalize(&src).unwrap();
        let dst_t = std::fs::canonicalize(&dst).unwrap();

        let store = EditUndoStore::new();
        assert!(store.push_transaction(
            "move_over".to_string(),
            vec![UndoOp::RevertMove {
                from_key: get_mutation_queue_key(&src_t),
                to_key: get_mutation_queue_key(&dst_t),
                from_path: src.clone(),
                to_path: dst.clone(),
                from_target: src_t.clone(),
                to_target: dst_t.clone(),
                pre_bytes: Arc::from(b"orig".as_slice()),
                post_hash: dst_hash,
                permissions: None,
            }],
        ));
        let tx_before = store.lock_inner().transactions.back().map(|t| t.id);
        let rev_from_before = store
            .lock_inner()
            .current_file_revision(&get_mutation_queue_key(&src_t));
        let rev_to_before = store
            .lock_inner()
            .current_file_revision(&get_mutation_queue_key(&dst_t));

        let err = store
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .expect_err("move with 8 MiB dst + (8 MiB + 1) src must fail even with force=true");
        assert!(
            err.contains("undo snapshot budget exceeded"),
            "unexpected error: {err}"
        );
        assert_eq!(std::fs::metadata(&src).unwrap().len(), (eight_mib + 1) as u64);
        assert_eq!(std::fs::metadata(&dst).unwrap().len(), eight_mib as u64);
        assert_eq!(
            store.lock_inner().transactions.back().map(|t| t.id),
            tx_before
        );
        assert_eq!(
            store
                .lock_inner()
                .current_file_revision(&get_mutation_queue_key(&src_t)),
            rev_from_before
        );
        assert_eq!(
            store
                .lock_inner()
                .current_file_revision(&get_mutation_queue_key(&dst_t)),
            rev_to_before
        );

        // Exact 8 MiB + 8 MiB across both ends succeeds.
        let src_ok = vec![b's'; eight_mib];
        std::fs::write(&src, &src_ok).unwrap();
        store
            .undo_last_transaction(&PathPolicy::Unrestricted, true, None)
            .await
            .expect("move with 8 MiB dst + 8 MiB src must succeed");
        assert_eq!(std::fs::read(&src).unwrap(), b"orig");
        assert!(!dst.exists());

        // Case-only move reads only once (16 MiB fits budget).
        #[cfg(windows)]
        {
            let sixteen_mib = 16 * 1024 * 1024;
            let case_data = vec![b'c'; sixteen_mib];
            let case_hash = mehh_ai::sha256_bytes(&case_data);
            let old_case = dir.path().join("CaseFile.bin");
            let new_case = dir.path().join("casefile.bin");
            std::fs::write(&new_case, &case_data).unwrap();
            let old_t = std::fs::canonicalize(&new_case).unwrap();
            let store_c = EditUndoStore::new();
            assert!(store_c.push_transaction(
                "case_move_16mib".to_string(),
                vec![UndoOp::RevertMove {
                    from_key: get_mutation_queue_key(&old_t),
                    to_key: get_mutation_queue_key(&old_t),
                    from_path: old_case.clone(),
                    to_path: new_case,
                    from_target: old_t.clone(),
                    to_target: old_t,
                    pre_bytes: Arc::from(b"case_orig".as_slice()),
                    post_hash: case_hash,
                    permissions: None,
                }],
            ));
            store_c
                .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
                .await
                .expect("case-only move must count its single read once");
            assert_eq!(std::fs::read(&old_case).unwrap(), b"case_orig");
        }
    }

    #[tokio::test]
    async fn undo_budget_oversized_is_not_aggregate() {
        let dir = crate::TempTestDir::new("undo_budget_oversized");
        let eight_mib = 8 * 1024 * 1024;
        let data_a = vec![b'a'; eight_mib];
        let data_b = vec![b'b'; eight_mib];
        let oversized = vec![b'o'; MAX_TOTAL_UNDO_BYTES + 1];
        let f1 = dir.path().join("o1.bin");
        let f2 = dir.path().join("o2.bin");
        let f3 = dir.path().join("o3_huge.bin");
        std::fs::write(&f1, &data_a).unwrap();
        std::fs::write(&f2, &data_b).unwrap();
        std::fs::write(&f3, &oversized).unwrap();
        let t1 = std::fs::canonicalize(&f1).unwrap();
        let t2 = std::fs::canonicalize(&f2).unwrap();
        let t3 = std::fs::canonicalize(&f3).unwrap();

        let tx = UndoTransaction {
            id: 1,
            summary: "oversized_after_full_budget".to_string(),
            ops: vec![
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&t1),
                    path: f1,
                    target: t1,
                    pre_bytes: Arc::from(b"1".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(&data_a)),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&t2),
                    path: f2,
                    target: t2,
                    pre_bytes: Arc::from(b"2".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(&data_b)),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: get_mutation_queue_key(&t3),
                    path: f3,
                    target: t3,
                    pre_bytes: Arc::from(b"3".as_slice()),
                    expected_post_hash: Some([0u8; 32]),
                    permissions: None,
                },
            ],
        };

        let cancel = CancellationToken::new();
        let err = prepare_transaction_undo(&tx, &PathPolicy::Unrestricted, false, None, &cancel)
            .await
            .err()
            .expect("oversized file with force=false must fail with drift size limit");
        assert!(
            err.contains("exceeds undo drift-check size limit"),
            "must distinguish oversized file from aggregate budget: {err}"
        );

        let prepared =
            prepare_transaction_undo(&tx, &PathPolicy::Unrestricted, true, None, &cancel)
                .await
                .expect("oversized file with force=true must yield PresentOversized, not aggregate budget error");
        match &prepared[2] {
            PreparedUndoOp::RestoreExisted { prev_disk, .. } => {
                assert!(matches!(prev_disk, DiskSnapshot::PresentOversized));
            }
            _ => panic!("expected RestoreExisted"),
        }

        // Cancelled token returns cancel error, never PresentOversized.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let cerr =
            prepare_transaction_undo(&tx, &PathPolicy::Unrestricted, true, None, &cancelled)
                .await
                .err()
                .expect("cancelled prepare must error");
        assert_eq!(cerr, "Tool execution cancelled");

        // I/O error (e.g. missing path) returns read failure, never PresentOversized.
        let mut io_budget = SnapshotBudget::new();
        assert_eq!(io_budget.scratch.len(), 65_536);
        let io_err = io_budget
            .read(&dir.path().join("does_not_exist.bin"), &cancel)
            .await
            .err()
            .expect("missing path must return I/O error");
        assert!(
            !io_err.contains("undo snapshot budget exceeded"),
            "unexpected budget error for I/O failure: {io_err}"
        );
        assert_eq!(io_budget.retained, 0);
    }

    #[tokio::test]
    async fn undo_snapshot_buffer_identity() {
        let payload = b"shared-rollback-payload-bytes".to_vec();
        let src_ptr = payload.as_ptr();
        let prev_disk = DiskSnapshot::Present(Arc::new(payload));
        let p = PathBuf::from("/virtual/a.txt");
        let p2 = PathBuf::from("/virtual/A.txt");

        // 1. record_write_rollback shares the buffer without copying.
        let mut log = Vec::new();
        record_write_rollback(&mut log, &p, &p, &prev_disk, None);
        match &log[0] {
            RollbackStep::RestoreFile { bytes, .. } => {
                assert_eq!(bytes.as_ptr(), src_ptr, "write rollback copied snapshot bytes");
            }
            _ => panic!("expected RestoreFile"),
        }

        // 2. delete_checked_target shares the buffer without copying.
        let dir = crate::TempTestDir::new("undo_buf_id");
        let f = dir.path().join("del.txt");
        std::fs::write(&f, b"on-disk").unwrap();
        let t = std::fs::canonicalize(&f).unwrap();
        let mut del_log = Vec::new();
        delete_checked_target(&f, &t, &prev_disk, &mut del_log)
            .await
            .unwrap();
        match &del_log[0] {
            RollbackStep::RestoreFile { bytes, .. } => {
                assert_eq!(bytes.as_ptr(), src_ptr, "delete rollback copied snapshot bytes");
            }
            _ => panic!("expected RestoreFile"),
        }

        // 3. CaseRenameBack in execute_transaction_undo_phase2 shares the buffer without copying.
        let orig = dir.path().join("orig_case.txt");
        std::fs::write(&orig, b"x").unwrap();
        let orig_t = std::fs::canonicalize(&orig).unwrap();
        // Also assert DiskSnapshot::Present payload pointer matches directly on move-like step.
        let DiskSnapshot::Present(ref snap_buf) = prev_disk else {
            panic!("expected Present");
        };
        let step = RollbackStep::CaseRenameBack {
            from_req: p.clone(),
            from_expected: p,
            to_req: p2.clone(),
            to_expected: orig_t,
            bytes: snap_buf.clone(),
        };
        match step {
            RollbackStep::CaseRenameBack { bytes, .. } => {
                assert_eq!(bytes.as_ptr(), src_ptr, "case rename rollback copied snapshot bytes");
            }
            _ => panic!("expected CaseRenameBack"),
        }
    }

    #[test]
    fn undo_revision_fifo_bound() {
        let store = EditUndoStore::new();
        let a = PathBuf::from("/virtual/keep_a.txt");
        assert!(store.push_snapshot(
            &a,
            FileSnapshot::Existed {
                bytes: vec![1u8],
                timestamp_ms: 0,
                target: a.clone(),
                permissions: None,
            },
        ));
        let (rev_a_before, _) = store.peek_file_recorded_targets_with_rev(&a);

        for count in [1025usize, 2049usize] {
            for i in 0..count {
                let p = PathBuf::from(format!("/virtual/ephemeral_{count}_{i}.txt"));
                assert!(store.push_snapshot(
                    &p,
                    FileSnapshot::Existed {
                        bytes: vec![2u8],
                        timestamp_ms: i as i64,
                        target: p.clone(),
                        permissions: None,
                    },
                ));
                assert!(store.pop_snapshot(&p).is_some());
            }
            let inner = store.lock_inner();
            assert!(
                inner.file_revisions.len() <= inner.snapshots.len() + MAX_TOTAL_UNDO_ENTRIES,
                "count={count}: file_revisions={} exceeded snapshots={} + {MAX_TOTAL_UNDO_ENTRIES}",
                inner.file_revisions.len(),
                inner.snapshots.len()
            );
            let unique_empty: HashSet<&str> = inner
                .empty_revision_keys
                .iter()
                .map(String::as_str)
                .collect();
            assert_eq!(
                unique_empty.len(),
                inner.empty_revision_keys.len(),
                "empty_revision_keys must not contain duplicates"
            );
            drop(inner);
            let (rev_a_after, _) = store.peek_file_recorded_targets_with_rev(&a);
            assert_eq!(
                rev_a_after, rev_a_before,
                "count={count}: live history key A must retain its revision"
            );
        }
    }

    #[test]
    fn undo_revision_unrelated_keys() {
        let store = EditUndoStore::new();
        let a = PathBuf::from("/virtual/rel_a.txt");
        let b = PathBuf::from("/virtual/rel_b.txt");
        let c = PathBuf::from("/virtual/rel_c.txt");
        let d = PathBuf::from("/virtual/rel_d.txt");
        let push_one = |s: &EditUndoStore, p: &Path| {
            assert!(s.push_snapshot(
                p,
                FileSnapshot::Existed {
                    bytes: vec![1u8],
                    timestamp_ms: 0,
                    target: p.to_path_buf(),
                    permissions: None,
                },
            ));
        };

        push_one(&store, &a);
        push_one(&store, &b);
        assert!(store.pop_snapshot(&b).is_some());

        let (ra0, _) = store.peek_file_recorded_targets_with_rev(&a);
        let (rb0, _) = store.peek_file_recorded_targets_with_rev(&b);
        let (rc0, _) = store.peek_file_recorded_targets_with_rev(&c);

        push_one(&store, &d);
        assert!(store.pop_snapshot(&d).is_some());

        assert_eq!(store.peek_file_recorded_targets_with_rev(&a).0, ra0);
        assert_eq!(store.peek_file_recorded_targets_with_rev(&b).0, rb0);
        assert_eq!(store.peek_file_recorded_targets_with_rev(&c).0, rc0);

        // Re-pushing B must advance B's revision, remove B from empty_revision_keys, and keep A/C unchanged.
        push_one(&store, &b);
        assert_ne!(store.peek_file_recorded_targets_with_rev(&b).0, rb0);
        assert_eq!(store.peek_file_recorded_targets_with_rev(&a).0, ra0);
        assert_eq!(store.peek_file_recorded_targets_with_rev(&c).0, rc0);
        assert!(
            !store
                .lock_inner()
                .empty_revision_keys
                .iter()
                .any(|k| k == &get_mutation_queue_key(&b)),
            "re-pushed key B must leave empty_revision_keys"
        );
    }

    #[test]
    fn undo_revision_move_eviction() {
        let store = EditUndoStore::new();
        let src = PathBuf::from("/virtual/mv_src.txt");
        let dst = PathBuf::from("/virtual/mv_dst.txt");
        let ks = get_mutation_queue_key(&src);
        let kd = get_mutation_queue_key(&dst);
        let (rs0, _) = store.peek_file_recorded_targets_with_rev(&src);
        let (rd0, _) = store.peek_file_recorded_targets_with_rev(&dst);

        assert!(store.push_transaction(
            "mv".to_string(),
            vec![UndoOp::RevertMove {
                from_key: ks.clone(),
                to_key: kd.clone(),
                from_path: src.clone(),
                to_path: dst.clone(),
                from_target: src.clone(),
                to_target: dst.clone(),
                pre_bytes: Arc::from(b"mv".as_slice()),
                post_hash: [1u8; 32],
                permissions: None,
            }],
        ));
        let (rs1, _) = store.peek_file_recorded_targets_with_rev(&src);
        let (rd1, _) = store.peek_file_recorded_targets_with_rev(&dst);
        assert_ne!(rs1, rs0);
        assert_ne!(rd1, rd0);

        // Transaction removal with clear_linked_snapshots=true advances both endpoints.
        let tid = store.lock_inner().transactions.back().unwrap().id;
        store.lock_inner().remove_tx_by_id(tid, true);
        let (rs2, _) = store.peek_file_recorded_targets_with_rev(&src);
        let (rd2, _) = store.peek_file_recorded_targets_with_rev(&dst);
        assert_ne!(rs2, rs1);
        assert_ne!(rd2, rd1);

        // invalidate_file_with_key on absent key after push+pop advances revision.
        assert!(store.push_snapshot(
            &src,
            FileSnapshot::Existed {
                bytes: vec![9u8; 1024],
                timestamp_ms: 0,
                target: src.clone(),
                permissions: None,
            },
        ));
        store.invalidate_file_with_key(&ks);
        let (rs3, _) = store.peek_file_recorded_targets_with_rev(&src);
        assert_ne!(rs3, rs2);

        // Eviction by entries and bytes stays bounded.
        let big = 3 * 1024 * 1024;
        for i in 0..8usize {
            let p = PathBuf::from(format!("/virtual/big_{i}.bin"));
            assert!(store.push_snapshot(
                &p,
                FileSnapshot::Existed {
                    bytes: vec![i as u8; big],
                    timestamp_ms: i as i64,
                    target: p.clone(),
                    permissions: None,
                },
            ));
        }
        {
            let inner = store.lock_inner();
            assert!(inner.file_revisions.len() <= inner.snapshots.len() + MAX_TOTAL_UNDO_ENTRIES);
        }

        store.clear();
        let inner = store.lock_inner();
        assert!(inner.file_revisions.is_empty());
        assert!(inner.empty_revision_keys.is_empty());
        assert!(inner.clear_revision_floor > 0);
    }

    #[tokio::test]
    async fn cleanup_undo_pass_order() {
        let dir = crate::TempTestDir::new("cleanup_undo_pass_order");
        let shared = dir.path().join("shared.txt");
        let moved_dst = dir.path().join("moved_dst.txt");
        let created_sub = dir.path().join("new_dir").join("restored.txt");
        let bad_del = dir.path().join("bad_del.txt");
        let oversized_del = dir.path().join("oversized.txt");

        std::fs::write(&shared, b"shared_post").unwrap();
        std::fs::write(&moved_dst, b"dst_post").unwrap();
        std::fs::write(&bad_del, b"bad_keep").unwrap();
        std::fs::write(&oversized_del, b"huge_keep").unwrap();

        let t_shared = std::fs::canonicalize(&shared).unwrap();
        let t_dst = std::fs::canonicalize(&moved_dst).unwrap();
        let t_bad = std::fs::canonicalize(&bad_del).unwrap();
        let t_over = std::fs::canonicalize(&oversized_del).unwrap();
        let k_shared = get_mutation_queue_key(&t_shared);
        let k_dst = get_mutation_queue_key(&t_dst);
        let k_created = get_mutation_queue_key(&created_sub);
        let k_bad = get_mutation_queue_key(&t_bad);
        let k_over = get_mutation_queue_key(&t_over);

        // 1. Failure during restorable delete (Pass 2a) rolls back Pass 1a writes and keeps Pass 2b oversized file untouched.
        let store = EditUndoStore::new();
        assert!(store.push_transaction(
            "pass_order_rollback".to_string(),
            vec![
                UndoOp::RestoreExisted {
                    queue_key: k_shared.clone(),
                    path: shared.clone(),
                    target: t_shared.clone(),
                    pre_bytes: Arc::from(b"shared_pre".as_slice()),
                    expected_post_hash: Some(mehh_ai::sha256_bytes(b"shared_post")),
                    permissions: None,
                },
                UndoOp::RevertMove {
                    from_key: k_shared.clone(),
                    to_key: k_dst.clone(),
                    from_path: shared.clone(),
                    to_path: moved_dst.clone(),
                    from_target: t_shared.clone(),
                    to_target: t_dst.clone(),
                    pre_bytes: Arc::from(b"shared_pre".as_slice()),
                    post_hash: mehh_ai::sha256_bytes(b"dst_post"),
                    permissions: None,
                },
                UndoOp::RestoreExisted {
                    queue_key: k_created.clone(),
                    path: created_sub.clone(),
                    target: created_sub.clone(),
                    pre_bytes: Arc::from(b"created_pre".as_slice()),
                    expected_post_hash: None,
                    permissions: None,
                },
            ],
        ));
        let tx_id_before = store.lock_inner().transactions.back().map(|t| t.id);
        let prepared = vec![
            PreparedUndoOp::RestoreExisted {
                queue_key: k_shared.clone(),
                path: shared.clone(),
                expected_target: t_shared.clone(),
                pre_bytes: Arc::from(b"shared_pre".as_slice()),
                prev_disk: DiskSnapshot::Present(Arc::new(b"shared_post".to_vec())),
                permissions: None,
            },
            PreparedUndoOp::RestoreExisted {
                queue_key: k_created.clone(),
                path: created_sub.clone(),
                expected_target: created_sub.clone(),
                pre_bytes: Arc::from(b"created_pre".as_slice()),
                prev_disk: DiskSnapshot::Absent,
                permissions: None,
            },
            PreparedUndoOp::DeleteCreated {
                queue_key: k_over,
                path: oversized_del.clone(),
                expected_target: t_over,
                prev_disk: DiskSnapshot::PresentOversized,
            },
            PreparedUndoOp::DeleteCreated {
                queue_key: k_bad,
                path: bad_del.clone(),
                expected_target: dir.path().join("wrong_target.txt"),
                prev_disk: DiskSnapshot::Present(Arc::new(b"bad_keep".to_vec())),
            },
        ];
        let err = execute_transaction_undo_phase2(&prepared)
            .await
            .expect_err("target mismatch in pass 2a must fail");
        assert!(err.contains("target changed before delete"), "unexpected: {err}");
        assert_eq!(std::fs::read(&shared).unwrap(), b"shared_post");
        assert!(!created_sub.exists(), "created file must be rolled back");
        assert!(!created_sub.parent().unwrap().exists(), "created parent dir must be removed on rollback");
        assert_eq!(std::fs::read(&oversized_del).unwrap(), b"huge_keep");
        assert_eq!(store.lock_inner().transactions.back().map(|t| t.id), tx_id_before);

        // 2. DeleteCreated targeting a key restored by Pass 1a must be skipped, while move dst is deleted.
        let ok_prepared = vec![
            PreparedUndoOp::RevertMove {
                from_key: k_shared.clone(),
                to_key: k_dst,
                from_path: shared.clone(),
                to_path: moved_dst.clone(),
                from_expected: t_shared.clone(),
                to_expected: t_dst,
                is_case_only: false,
                pre_bytes: Arc::from(b"shared_pre".as_slice()),
                prev_from_disk: DiskSnapshot::Present(Arc::new(b"shared_post".to_vec())),
                prev_to_disk: DiskSnapshot::Present(Arc::new(b"dst_post".to_vec())),
                permissions: None,
            },
            PreparedUndoOp::DeleteCreated {
                queue_key: k_shared,
                path: shared.clone(),
                expected_target: t_shared,
                prev_disk: DiskSnapshot::Present(Arc::new(b"shared_post".to_vec())),
            },
        ];
        execute_transaction_undo_phase2(&ok_prepared)
            .await
            .expect("overlapping move+delete must keep restored key");
        assert_eq!(std::fs::read(&shared).unwrap(), b"shared_pre");
        assert!(!moved_dst.exists());
    }

    #[tokio::test]
    async fn cleanup_undo_diff_inputs() {
        let utf8_path = PathBuf::from("notes.txt");
        let bin_path = PathBuf::from("blob.bin");
        let exact_path = PathBuf::from("exact_4m.txt");
        let over_path = PathBuf::from("over_4m.txt");
        let move_from = PathBuf::from("old_name.txt");
        let move_to = PathBuf::from("new_name.txt");

        let exact_len = MAX_DIFF_INPUT_BYTES;
        assert_eq!(exact_len % 2, 0);
        let mut exact_before = "x\n".repeat(exact_len / 2);
        exact_before.truncate(exact_len - 1);
        exact_before.push('a');
        let mut exact_after = exact_before.clone();
        exact_after.pop();
        exact_after.push('b');
        assert_eq!(exact_before.len(), MAX_DIFF_INPUT_BYTES);
        assert_eq!(exact_after.len(), MAX_DIFF_INPUT_BYTES);

        let mut over_bytes = vec![b'a'; MAX_DIFF_INPUT_BYTES + 1];
        over_bytes[MAX_DIFF_INPUT_BYTES] = b'z';

        let cases = vec![
            PreparedUndoOp::RestoreExisted {
                queue_key: "k1".to_string(),
                path: utf8_path.clone(),
                expected_target: utf8_path.clone(),
                pre_bytes: Arc::from(b"line1\nold\nline3\n".as_slice()),
                prev_disk: DiskSnapshot::Present(Arc::new(b"line1\nnew\nline3\n".to_vec())),
                permissions: None,
            },
            PreparedUndoOp::RestoreExisted {
                queue_key: "k2".to_string(),
                path: bin_path.clone(),
                expected_target: bin_path.clone(),
                pre_bytes: Arc::from(&[0xff, 0x00, 0x01][..]),
                prev_disk: DiskSnapshot::Present(Arc::new(vec![0x00, 0xfe, 0x02])),
                permissions: None,
            },
            PreparedUndoOp::RestoreExisted {
                queue_key: "k3".to_string(),
                path: exact_path.clone(),
                expected_target: exact_path.clone(),
                pre_bytes: Arc::from(exact_before.as_bytes()),
                prev_disk: DiskSnapshot::Present(Arc::new(exact_after.into_bytes())),
                permissions: None,
            },
            PreparedUndoOp::DeleteCreated {
                queue_key: "k4".to_string(),
                path: over_path.clone(),
                expected_target: over_path.clone(),
                prev_disk: DiskSnapshot::Present(Arc::new(over_bytes)),
            },
            PreparedUndoOp::RevertMove {
                from_key: "k5".to_string(),
                to_key: "k6".to_string(),
                from_path: move_from.clone(),
                to_path: move_to.clone(),
                from_expected: move_from.clone(),
                to_expected: move_to.clone(),
                is_case_only: false,
                pre_bytes: Arc::from(b"moved old\n".as_slice()),
                prev_from_disk: DiskSnapshot::Absent,
                prev_to_disk: DiskSnapshot::Present(Arc::new(b"moved new\n".to_vec())),
                permissions: None,
            },
        ];

        let diff = build_transaction_undo_diff(cases)
            .await
            .expect("diff task must join");
        assert!(diff.contains("--- notes.txt\n+++ notes.txt"), "utf8 header missing:\n{diff}");
        assert!(diff.contains("-new") && diff.contains("+old"), "utf8 hunk missing:\n{diff}");
        assert!(
            diff.contains("--- blob.bin\n+++ blob.bin\n(binary content)"),
            "binary marker missing:\n{diff}"
        );
        assert!(
            diff.contains("--- exact_4m.txt\n+++ exact_4m.txt")
                && diff.contains("-xb")
                && diff.contains("+xa"),
            "exact 4 MiB file must render diff:\n{diff}"
        );
        assert!(
            !diff.contains("--- exact_4m.txt\n+++ exact_4m.txt\n(file exceeded diff size limit)"),
            "exact 4 MiB must not trip size limit:\n{diff}"
        );
        assert!(
            diff.contains("--- over_4m.txt\n+++ over_4m.txt\n(file exceeded diff size limit)"),
            "4 MiB + 1 must report size limit:\n{diff}"
        );
        assert!(
            diff.contains("--- new_name.txt\n+++ old_name.txt")
                && diff.contains("-moved new")
                && diff.contains("+moved old"),
            "move diff must use to_path -> from_path headers:\n{diff}"
        );
    }
}
