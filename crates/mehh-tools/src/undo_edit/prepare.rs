use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mehh_ai::sha256_bytes;
use tokio_util::sync::CancellationToken;

use crate::core::context::PathPolicy;

use super::{UndoOp, UndoTransaction, MAX_TOTAL_UNDO_BYTES};

#[derive(Clone)]
pub(super) enum DiskSnapshot {
    Absent,
    Present(Arc<[u8]>),
    PresentOversized,
}

fn is_case_only_move(from_key: &str, to_key: &str, from_target: &Path, to_target: &Path) -> bool {
    from_key == to_key || crate::core::fs::targets_match(from_target, to_target)
}

pub(super) enum PreparedUndoOp {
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

pub(super) struct SnapshotBudget {
    pub(super) retained: usize,
    pub(super) scratch: Vec<u8>,
    cache: HashMap<PathBuf, DiskSnapshot>,
}

impl SnapshotBudget {
    pub(super) fn new() -> Self {
        Self {
            retained: 0,
            scratch: vec![0u8; SNAPSHOT_SCRATCH_BYTES],
            cache: HashMap::new(),
        }
    }

    pub(super) async fn read(
        &mut self,
        path: &Path,
        cancel: &CancellationToken,
    ) -> Result<DiskSnapshot, String> {
        use tokio::io::AsyncReadExt;

        debug_assert_eq!(self.scratch.len(), SNAPSHOT_SCRATCH_BYTES);
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }
        let cache_key = crate::core::context::normalize_path_for_comparison(path);
        if let Some(cached) = self.cache.get(&cache_key) {
            return Ok(cached.clone());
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
                self.cache
                    .insert(cache_key, DiskSnapshot::PresentOversized);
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
                let snap = DiskSnapshot::Present(Arc::from(buf));
                self.cache.insert(cache_key, snap.clone());
                return Ok(snap);
            }
            total_read = total_read
                .checked_add(n)
                .ok_or_else(|| "undo snapshot size overflow".to_string())?;
            if total_read > MAX_TOTAL_UNDO_BYTES {
                drop(buf);
                self.cache
                    .insert(cache_key, DiskSnapshot::PresentOversized);
                return Ok(DiskSnapshot::PresentOversized);
            }
            if !over_budget {
                let remaining_budget = MAX_TX_DISK_BYTES.saturating_sub(self.retained);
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
    drift: &mut bool,
    budget: &mut SnapshotBudget,
    cancel: &CancellationToken,
) -> Result<DiskSnapshot, String> {
    match budget.read(target, cancel).await {
        Ok(DiskSnapshot::Present(bytes)) => {
            if !force && sha256_bytes(&bytes) != expected_hash {
                *drift = true;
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

pub(super) async fn prepare_transaction_undo(
    tx: &UndoTransaction,
    path_policy: &PathPolicy,
    force: bool,
    inspected_targets: Option<&HashMap<String, PathBuf>>,
    cancel: &CancellationToken,
) -> Result<Vec<PreparedUndoOp>, String> {
    prepare_checked(tx, path_policy, force, inspected_targets, cancel, &mut false).await
}

pub(super) async fn prepare_checked(
    tx: &UndoTransaction,
    path_policy: &PathPolicy,
    force: bool,
    inspected_targets: Option<&HashMap<String, PathBuf>>,
    cancel: &CancellationToken,
    drift: &mut bool,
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
                if !is_case_only_move(from_key, to_key, from_target, to_target) {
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
                                drift,
                                &mut budget,
                                cancel,
                            )
                            .await?
                        }
                        None => {
                            if !force && !vacated_by_tx.contains(queue_key) {
                                *drift = true;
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
                            *drift = true;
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
                            drift,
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

                let is_case_only = is_case_only_move(from_key, to_key, &current_from, &current_to);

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
                                drift,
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
                                *drift = true;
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
                                drift,
                                &mut budget,
                                cancel,
                            )
                            .await?
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            if !force {
                                *drift = true;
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
                                *drift = true;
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
