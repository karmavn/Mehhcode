use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::core::fs::{
    atomic_case_rename_with_bytes, atomic_write_checked_with_permissions,
    create_parent_dirs_with_rollback, remove_file_clearing_readonly_checked, run_rollback,
    RollbackStep,
};

use super::{DiskSnapshot, PreparedUndoOp};

pub(super) fn record_write_rollback(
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

pub(super) async fn delete_checked_target(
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

#[derive(Debug)]
pub(super) struct Phase2Error {
    pub(super) message: String,
    pub(super) rollback_failed: bool,
}

pub(super) async fn execute_transaction_undo_phase2(
    prepared: &[PreparedUndoOp],
) -> Result<(), Phase2Error> {
    let mut rollback_log = Vec::new();
    let mut restored_keys: HashSet<&str> = HashSet::new();

    let res: Result<(), String> = async {
        // Pass 1a: normal restores and cross-path move writes before case renames and deletions.
        // Run restorable overwrites first so a later failure never clobbers an unrestorable >16 MiB file.
        for oversized_pass in [false, true] {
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
                if matches!(prev_disk, DiskSnapshot::PresentOversized) != oversized_pass {
                    continue;
                }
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
                permissions,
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
                if let Some(perms) = permissions {
                    let _ = tokio::fs::set_permissions(from_path, perms.clone()).await;
                }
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
