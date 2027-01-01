use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use super::{
    FileSnapshot, UndoTransaction, MAX_SNAPSHOTS_PER_FILE, MAX_TOTAL_UNDO_BYTES,
    MAX_TOTAL_UNDO_ENTRIES,
};

#[derive(Debug, Clone)]
pub(super) enum StoredSnapshot {
    Existed {
        bytes: Arc<[u8]>,
        timestamp_ms: i64,
        target: PathBuf,
        tx_id: Option<u64>,
        permissions: Option<std::fs::Permissions>,
        /// Hash of the content the recorded edit produced. `None` for both
        /// standalone snapshots recorded through `push_snapshot` (which cannot
        /// prove the current file is still the content that edit produced) and
        /// recorded deletions (distinguished by `expected_deleted: true`).
        post_hash: Option<[u8; 32]>,
        /// `true` when recorded via `UndoOp::RestoreExisted { expected_post_hash: None, .. }`,
        /// indicating the file is expected to be absent on disk.
        expected_deleted: bool,
    },
    DidNotExist {
        target: PathBuf,
        tx_id: Option<u64>,
        /// Hash of the created content; see `Existed::post_hash`.
        post_hash: Option<[u8; 32]>,
    },
    MoveEndpoint {
        from_path: PathBuf,
        to_path: PathBuf,
        pre_bytes: Option<Arc<[u8]>>,
        tx_id: Option<u64>,
    },
}

impl StoredSnapshot {
    pub(super) fn from_public(snapshot: FileSnapshot, tx_id: Option<u64>) -> Self {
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
                post_hash: None,
                expected_deleted: false,
            },
            FileSnapshot::DidNotExist { target } => Self::DidNotExist {
                target,
                tx_id,
                post_hash: None,
            },
        }
    }

    pub(super) fn to_public(&self) -> Option<FileSnapshot> {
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

    pub(super) fn tx_id(&self) -> Option<u64> {
        match self {
            Self::Existed { tx_id, .. }
            | Self::DidNotExist { tx_id, .. }
            | Self::MoveEndpoint { tx_id, .. } => *tx_id,
        }
    }

    pub(super) fn set_tx_id(&mut self, next: Option<u64>) {
        match self {
            Self::Existed { tx_id, .. }
            | Self::DidNotExist { tx_id, .. }
            | Self::MoveEndpoint { tx_id, .. } => *tx_id = next,
        }
    }

    pub(super) fn bytes(&self) -> Option<&Arc<[u8]>> {
        match self {
            Self::Existed { bytes, .. } => Some(bytes),
            Self::DidNotExist { .. } => None,
            Self::MoveEndpoint { pre_bytes, .. } => pre_bytes.as_ref(),
        }
    }
}

#[derive(Debug)]
pub(super) struct EditUndoStoreInner {
    pub(super) snapshots: HashMap<String, VecDeque<StoredSnapshot>>,
    pub(super) transactions: VecDeque<UndoTransaction>,
    pub(super) next_tx_id: u64,
    pub(super) next_file_revision: u64,
    pub(super) clear_revision_floor: u64,
    pub(super) file_revisions: HashMap<String, u64>,
    pub(super) empty_revision_keys: VecDeque<String>,
    pub(super) total_bytes: usize,
    pub(super) order: VecDeque<String>,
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

pub(super) fn count_arc_slice(bytes: &Arc<[u8]>, seen: &mut HashSet<usize>, total: &mut usize) {
    if bytes.is_empty() {
        return;
    }
    let ptr = Arc::as_ptr(bytes) as *const u8 as usize;
    if seen.insert(ptr) {
        *total += bytes.len();
    }
}

impl EditUndoStoreInner {
    pub(super) fn bump_file_revision(&mut self, key: &str) {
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

    pub(super) fn current_file_revision(&self, key: &str) -> u64 {
        self.file_revisions
            .get(key)
            .copied()
            .unwrap_or(self.clear_revision_floor)
    }

    pub(super) fn recompute_total_bytes(&mut self) {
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

    pub(super) fn detach_tx_from_snapshots(&mut self, initial_tx_id: u64) {
        let mut worklist = VecDeque::from([initial_tx_id]);
        let mut seen_tids = HashSet::from([initial_tx_id]);
        let mut bytes_changed = false;
        let mut changed_keys = HashSet::new();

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
                            changed_keys.insert(key.clone());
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
                    changed_keys.insert(key.clone());
                    bytes_changed = true;
                }
            }
            for tid in drained_tids {
                if seen_tids.insert(tid) {
                    worklist.push_back(tid);
                }
            }
        }

        for key in changed_keys {
            self.bump_file_revision(&key);
        }
        if bytes_changed {
            self.recompute_total_bytes();
        }
    }

    pub(super) fn remove_tx_by_id(&mut self, tx_id: u64, clear_linked_snapshots: bool) {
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
            self.recompute_total_bytes();
        } else {
            self.detach_tx_from_snapshots(tx_id);
        }
    }

    pub(super) fn evict_for_budget(&mut self, incoming_entries: usize, incoming_bytes: usize) {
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
                self.remove_tx_by_id(old_tid, false);
                self.recompute_total_bytes();
            } else if needs_recompute {
                self.recompute_total_bytes();
            } else {
                self.total_bytes = self.total_bytes.saturating_sub(unshared_freed);
            }
        }
    }

    pub(super) fn push_stored_snapshot(&mut self, key: String, snapshot: StoredSnapshot) {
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
        self.recompute_total_bytes();
    }
}

pub(super) fn now_timestamp_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
