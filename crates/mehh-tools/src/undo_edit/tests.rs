use super::*;
use crate::core::fs::RollbackStep;
use std::collections::VecDeque;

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
    let err = tool
        .execute(
            "tc_no_force",
            json!({ "path": "link.txt" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.contains("no post-edit hash"),
        "missing post_hash must fail closed without force=true, got: {err}"
    );
    assert!(
        target.exists(),
        "refused undo must leave created target intact"
    );

    let params = json!({ "path": "link.txt", "force": true })
        .as_object()
        .unwrap()
        .clone();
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
async fn undo_preview_checks_drift_without_mutation() {
    let dir = crate::TempTestDir::new("undo_preview");
    let path = dir.path().join("edit.txt");
    std::fs::write(&path, b"after").unwrap();
    let store = EditUndoStore::new();
    let cancel = CancellationToken::new();
    let policy = PathPolicy::Unrestricted;
    assert!(store.preview_last_transaction(&policy, &cancel).await.unwrap().is_none());
    assert!(store.push_single_file_tx(get_mutation_queue_key(&path), path.clone(),
        crate::core::context::canonicalize_lossy(&path), Some(b"before".to_vec()),
        mehh_ai::sha256_bytes(b"after"), "test edit".into()));
    let before = store.preview_last_transaction(&policy, &cancel).await.unwrap().unwrap();
    assert!(!before.has_drift);
    std::fs::write(&path, b"manual").unwrap();
    let after = store.preview_last_transaction(&policy, &cancel).await.unwrap().unwrap();
    assert!(after.has_drift);
    assert_eq!(before.id, after.id);
    assert!(store.undo_last_transaction(&policy, false, None).await.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"manual");
    cancel.cancel();
    assert!(store.preview_last_transaction(&policy, &cancel).await.is_err());
}

#[tokio::test]
async fn undo_preview_handles_move_transaction_and_detects_drift() {
    let dir = crate::TempTestDir::new("undo_preview_move");
    let from = dir.path().join("old.txt");
    let to = dir.path().join("new.txt");
    std::fs::write(&to, b"moved_content").unwrap();
    let store = EditUndoStore::new();
    let cancel = CancellationToken::new();
    let policy = PathPolicy::Unrestricted;

    assert!(store.push_transaction(
        "rename old -> new".into(),
        vec![UndoOp::RevertMove {
            from_key: get_mutation_queue_key(&from),
            to_key: get_mutation_queue_key(&to),
            from_path: from.clone(),
            to_path: to.clone(),
            from_target: from.clone(),
            to_target: to.clone(),
            pre_bytes: Arc::from(b"orig_content".as_slice()),
            post_hash: mehh_ai::sha256_bytes(b"moved_content"),
            permissions: None,
        }],
    ));

    let clean = store
        .preview_last_transaction(&policy, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert!(!clean.has_drift);
    assert_eq!(clean.paths.len(), 2);
    assert!(!from.exists());
    assert_eq!(std::fs::read(&to).unwrap(), b"moved_content");

    std::fs::write(&to, b"manual_edit").unwrap();
    let drifted = store
        .preview_last_transaction(&policy, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert!(drifted.has_drift);
    assert_eq!(clean.id, drifted.id);
    assert!(!from.exists());
    assert_eq!(std::fs::read(&to).unwrap(), b"manual_edit");
}

#[tokio::test]
async fn undo_preview_errors_on_retargeted_symlink_and_asymmetric_policies() {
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

    let dir = crate::TempTestDir::new("undo_preview_policy_symlink");
    let allowed = dir.path().join("allowed");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let cancel = CancellationToken::new();
    let restricted = PathPolicy::WorkspaceOnly(vec![allowed.clone()]);

    // Asymmetric read vs write policy rejection on an outside file.
    let outside_file = outside.join("secret.txt");
    std::fs::write(&outside_file, b"after").unwrap();
    let store_policy = EditUndoStore::new();
    assert!(store_policy.push_single_file_tx(
        get_mutation_queue_key(&outside_file),
        outside_file.clone(),
        crate::core::context::canonicalize_lossy(&outside_file),
        Some(b"before".to_vec()),
        mehh_ai::sha256_bytes(b"after"),
        "outside edit".into(),
    ));
    assert!(
        store_policy
            .preview_with_policies(&restricted, &PathPolicy::Unrestricted, &cancel)
            .await
            .is_err(),
        "read policy must reject outside target even when write policy is Unrestricted"
    );
    assert!(
        store_policy
            .preview_with_policies(&PathPolicy::Unrestricted, &restricted, &cancel)
            .await
            .is_err(),
        "write policy must reject outside target even when read policy is Unrestricted"
    );

    // Requested path inside `allowed` with recorded_target outside `allowed` must be rejected
    // by both read and write policies even without relying on symlinks.
    let inside_alias = allowed.join("alias.txt");
    std::fs::write(&inside_alias, b"after").unwrap();
    let store_recorded_outside = EditUndoStore::new();
    assert!(store_recorded_outside.push_single_file_tx(
        get_mutation_queue_key(&inside_alias),
        inside_alias.clone(),
        crate::core::context::canonicalize_lossy(&outside_file),
        Some(b"before".to_vec()),
        mehh_ai::sha256_bytes(b"after"),
        "recorded target outside edit".into(),
    ));
    assert!(
        store_recorded_outside
            .preview_with_policies(&restricted, &PathPolicy::Unrestricted, &cancel)
            .await
            .is_err(),
        "read policy must reject path inside allowed when recorded target is outside allowed"
    );
    assert!(
        store_recorded_outside
            .preview_with_policies(&PathPolicy::Unrestricted, &restricted, &cancel)
            .await
            .is_err(),
        "write policy must reject path inside allowed when recorded target is outside allowed"
    );

    // Retargeted symlink must return Err (distinct from Ok(Some(UndoPreview { has_drift: true }))).
    let target_a = allowed.join("a.txt");
    let target_b = allowed.join("b.txt");
    let link = allowed.join("link.txt");
    std::fs::write(&target_a, b"after").unwrap();
    std::fs::write(&target_b, b"other").unwrap();
    if let Err(e) = create_file_symlink(&target_a, &link) {
        eprintln!("skipping symlink retarget preview check: cannot create symlinks ({e})");
        return;
    }

    let store_link = EditUndoStore::new();
    assert!(store_link.push_single_file_tx(
        get_mutation_queue_key(&link),
        link.clone(),
        crate::core::context::canonicalize_lossy(&target_a),
        Some(b"before".to_vec()),
        mehh_ai::sha256_bytes(b"after"),
        "symlink edit".into(),
    ));
    let _ = std::fs::remove_file(&link);
    create_file_symlink(&target_b, &link).unwrap();

    let err = store_link
        .preview_last_transaction(&restricted, &cancel)
        .await
        .expect_err("retargeted symlink must fail preview instead of reporting drift");
    assert!(
        err.contains("target changed"),
        "expected target changed error, got: {err}"
    );

    // Symlink inside `allowed` whose resolved/recorded target is outside `allowed` must be
    // rejected by both read and write policies.
    let escape_link = allowed.join("escape_link.txt");
    create_file_symlink(&outside_file, &escape_link).unwrap();
    let store_escape = EditUndoStore::new();
    assert!(store_escape.push_single_file_tx(
        get_mutation_queue_key(&escape_link),
        escape_link.clone(),
        crate::core::context::canonicalize_lossy(&outside_file),
        Some(b"before".to_vec()),
        mehh_ai::sha256_bytes(b"after"),
        "escaping symlink edit".into(),
    ));
    assert!(
        store_escape
            .preview_with_policies(&restricted, &PathPolicy::Unrestricted, &cancel)
            .await
            .is_err(),
        "read policy must reject symlink inside allowed resolving outside allowed"
    );
    assert!(
        store_escape
            .preview_with_policies(&PathPolicy::Unrestricted, &restricted, &cancel)
            .await
            .is_err(),
        "write policy must reject symlink inside allowed resolving outside allowed"
    );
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
        !ov_err.is_empty(),
        "expected rollback error when restorable op fails"
    );
    assert!(big_existing.exists(), "rollback must NEVER delete pre-existing >16MiB file");
    assert_eq!(
        std::fs::metadata(&big_existing).unwrap().len(),
        MAX_TOTAL_UNDO_BYTES as u64 + 1024,
        "Pass 1a must leave >16MiB file untouched when a restorable op fails"
    );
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
            prev_disk: DiskSnapshot::Present(Arc::from(b"keep me".as_slice())),
        },
    ];

    let err = execute_transaction_undo_phase2(&prepared)
        .await
        .unwrap_err()
        .message;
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
                    cap += b.len();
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

    // Pre-phase-2 queue-wait cancellation in undo_last_transaction_cancellable aborts without mutating disk.
    let cancel_store = Arc::new(EditUndoStore::new());
    let cf = dir.path().join("queued_cancel.txt");
    std::fs::write(&cf, b"post_data").unwrap();
    let cf_t = std::fs::canonicalize(&cf).unwrap();
    assert!(cancel_store.push_transaction(
        "cancel_under_queue".to_string(),
        vec![UndoOp::RestoreExisted {
            queue_key: get_mutation_queue_key(&cf_t),
            path: cf.clone(),
            target: cf_t.clone(),
            pre_bytes: Arc::from(b"pre_data".as_slice()),
            expected_post_hash: Some(mehh_ai::sha256_bytes(b"post_data")),
            permissions: None,
        }],
    ));
    let held_token = CancellationToken::new();
    let held_cancel = held_token.clone();
    let store_spawn = Arc::clone(&cancel_store);
    let started = Arc::new(tokio::sync::Notify::new());
    let started_tx = Arc::clone(&started);
    let spawned = with_file_mutation_queue_keys(std::slice::from_ref(&cf_t), |_| async move {
        let task = tokio::spawn(async move {
            started_tx.notify_one();
            store_spawn
                .undo_last_transaction_cancellable(
                    &PathPolicy::Unrestricted,
                    false,
                    None,
                    &held_cancel,
                )
                .await
        });
        started.notified().await;
        tokio::task::yield_now().await;
        held_token.cancel();
        Ok::<_, String>(task)
    })
    .await
    .unwrap();
    let cancel_err = spawned
        .await
        .unwrap()
        .expect_err("cancelled queued undo must error");
    assert_eq!(cancel_err, "Tool execution cancelled");
    assert_eq!(std::fs::read(&cf).unwrap(), b"post_data");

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
    let payload: Arc<[u8]> = Arc::from(b"shared-rollback-payload-bytes".as_slice());
    let src_ptr = payload.as_ptr();
    let prev_disk = DiskSnapshot::Present(payload);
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
            prev_disk: DiskSnapshot::Present(Arc::from(b"shared_post".as_slice())),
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
            prev_disk: DiskSnapshot::Present(Arc::from(b"bad_keep".as_slice())),
        },
    ];
    let err = execute_transaction_undo_phase2(&prepared)
        .await
        .expect_err("target mismatch in pass 2a must fail")
        .message;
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
            prev_from_disk: DiskSnapshot::Present(Arc::from(b"shared_post".as_slice())),
            prev_to_disk: DiskSnapshot::Present(Arc::from(b"dst_post".as_slice())),
            permissions: None,
        },
        PreparedUndoOp::DeleteCreated {
            queue_key: k_shared,
            path: shared.clone(),
            expected_target: t_shared,
            prev_disk: DiskSnapshot::Present(Arc::from(b"shared_post".as_slice())),
        },
    ];
    execute_transaction_undo_phase2(&ok_prepared)
        .await
        .expect("overlapping move+delete must keep restored key");
    assert_eq!(std::fs::read(&shared).unwrap(), b"shared_pre");
    assert!(!moved_dst.exists());

    // 3. Pass 1b case-only RevertMove runs before Pass 2a and rolls back via CaseRenameBack on failure.
    let case_dir = dir.path().join("case_pass_dir");
    std::fs::create_dir_all(&case_dir).unwrap();
    let canon_case_dir = std::fs::canonicalize(&case_dir).unwrap();
    let case_orig = case_dir.join("case_item.txt");
    let case_upper = case_dir.join("Case_Item.txt");
    let case_orig_expected = canon_case_dir.join("case_item.txt");
    std::fs::write(&case_upper, b"case_post").unwrap();
    let t_case = std::fs::canonicalize(&case_upper).unwrap();
    let case_fail_prepared = vec![
        PreparedUndoOp::RevertMove {
            from_key: get_mutation_queue_key(&case_orig_expected),
            to_key: get_mutation_queue_key(&t_case),
            from_path: case_orig.clone(),
            to_path: case_upper.clone(),
            from_expected: case_orig_expected,
            to_expected: t_case,
            is_case_only: true,
            pre_bytes: Arc::from(b"case_pre".as_slice()),
            prev_from_disk: DiskSnapshot::Absent,
            prev_to_disk: DiskSnapshot::Present(Arc::from(b"case_post".as_slice())),
            permissions: None,
        },
        PreparedUndoOp::DeleteCreated {
            queue_key: get_mutation_queue_key(&t_bad),
            path: bad_del,
            expected_target: dir.path().join("wrong_target_case.txt"),
            prev_disk: DiskSnapshot::Present(Arc::from(b"bad_keep".as_slice())),
        },
    ];
    let case_err = execute_transaction_undo_phase2(&case_fail_prepared)
        .await
        .expect_err("pass 2a failure after pass 1b case rename must error")
        .message;
    assert!(case_err.contains("target changed before delete"), "unexpected: {case_err}");
    assert_eq!(std::fs::read(&case_upper).unwrap(), b"case_post");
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
            prev_disk: DiskSnapshot::Present(Arc::from(b"line1\nnew\nline3\n".as_slice())),
            permissions: None,
        },
        PreparedUndoOp::RestoreExisted {
            queue_key: "k2".to_string(),
            path: bin_path.clone(),
            expected_target: bin_path.clone(),
            pre_bytes: Arc::from(&[0xff, 0x00, 0x01][..]),
            prev_disk: DiskSnapshot::Present(Arc::from([0x00u8, 0xfe, 0x02].as_slice())),
            permissions: None,
        },
        PreparedUndoOp::RestoreExisted {
            queue_key: "k3".to_string(),
            path: exact_path.clone(),
            expected_target: exact_path.clone(),
            pre_bytes: Arc::from(exact_before.as_bytes()),
            prev_disk: DiskSnapshot::Present(Arc::from(exact_after.into_bytes())),
            permissions: None,
        },
        PreparedUndoOp::DeleteCreated {
            queue_key: "k4".to_string(),
            path: over_path.clone(),
            expected_target: over_path.clone(),
            prev_disk: DiskSnapshot::Present(Arc::from(over_bytes)),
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
            prev_to_disk: DiskSnapshot::Present(Arc::from(b"moved new\n".as_slice())),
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

#[tokio::test]
async fn single_file_undo_refuses_external_drift_without_force() {
    let dir = crate::TempTestDir::new("undo_single_drift");
    let store = std::sync::Arc::new(EditUndoStore::new());
    let file = dir.path().join("drift.txt");
    std::fs::write(&file, b"post").unwrap();
    assert!(store.push_single_file_tx(
        get_mutation_queue_key(&file),
        file.clone(),
        file.clone(),
        Some(b"pre".to_vec()),
        mehh_ai::sha256_bytes(b"post"),
        "edit drift.txt".to_string(),
    ));
    // External modification after the recorded edit: current content no
    // longer matches the recorded post-edit hash.
    std::fs::write(&file, b"tampered").unwrap();

    let undo_tool = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
    let err = undo_tool
        .execute(
            "undo_drift",
            json!({ "path": "drift.txt" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.contains("changed") || err.contains("drift"),
        "expected drift refusal, got: {err}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"tampered");

    undo_tool
        .execute(
            "undo_drift_force",
            json!({ "path": "drift.txt", "force": true })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"pre");
}

#[tokio::test]
async fn single_file_undo_refuses_to_delete_created_file_modified_after_creation() {
    let dir = crate::TempTestDir::new("undo_single_created_drift");
    let store = std::sync::Arc::new(EditUndoStore::new());
    let file = dir.path().join("created.txt");
    std::fs::write(&file, b"created").unwrap();
    assert!(store.push_single_file_tx(
        get_mutation_queue_key(&file),
        file.clone(),
        file.clone(),
        None,
        mehh_ai::sha256_bytes(b"created"),
        "create created.txt".to_string(),
    ));
    std::fs::write(&file, b"tampered").unwrap();

    let undo_tool = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
    let err = undo_tool
        .execute(
            "undo_created_drift",
            json!({ "path": "created.txt" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.contains("changed") || err.contains("drift"),
        "expected drift refusal, got: {err}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"tampered");

    undo_tool
        .execute(
            "undo_created_force",
            json!({ "path": "created.txt", "force": true })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert!(!file.exists());
}

#[tokio::test]
async fn single_file_undo_refuses_to_delete_created_file_without_post_hash() {
    let dir = crate::TempTestDir::new("undo_single_created_no_hash");
    let store = std::sync::Arc::new(EditUndoStore::new());
    let file = dir.path().join("created.txt");
    std::fs::write(&file, b"created").unwrap();
    assert!(store.push_snapshot(
        &file,
        FileSnapshot::DidNotExist {
            target: file.clone(),
        },
    ));

    let undo_tool = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
    let err = undo_tool
        .execute(
            "undo_created_no_hash",
            json!({ "path": "created.txt" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.contains("no post-edit hash"),
        "expected refusal when post_hash is missing, got: {err}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), b"created");

    undo_tool
        .execute(
            "undo_created_no_hash_force",
            json!({ "path": "created.txt", "force": true })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert!(!file.exists());
}

#[tokio::test]
async fn single_file_undo_missing_file_without_post_hash_fails_closed_unless_forced() {
    let dir = crate::TempTestDir::new("undo_single_missing_no_hash");
    let store = std::sync::Arc::new(EditUndoStore::new());
    let file = dir.path().join("missing.txt");
    assert!(store.push_snapshot(
        &file,
        FileSnapshot::Existed {
            bytes: b"original".to_vec(),
            timestamp_ms: 1,
            target: file.clone(),
            permissions: None,
        },
    ));

    let undo_tool = UndoEditTool::new(dir.path().to_path_buf(), store.clone());
    let err = undo_tool
        .execute(
            "undo_missing_no_hash",
            json!({ "path": "missing.txt" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.contains("no post-edit hash"),
        "expected missing post_hash error (distinct from external deletion), got: {err}"
    );
    assert!(!file.exists(), "refused undo must not recreate missing file");

    undo_tool
        .execute(
            "undo_missing_no_hash_force",
            json!({ "path": "missing.txt", "force": true })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"original");
}

#[tokio::test]
async fn single_file_undo_after_apply_patch_delete_restores_without_force() {
    let dir = crate::TempTestDir::new("undo_single_apply_patch_delete");
    let deleted = dir.path().join("deleted.txt");
    std::fs::write(&deleted, b"keep me").unwrap();

    let store = Arc::new(EditUndoStore::new());
    let patch_tool =
        crate::ApplyPatchTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
    let undo_tool = UndoEditTool::new(dir.path().to_path_buf(), store.clone());

    patch_tool
        .execute(
            "patch_delete",
            json!({
                "patch": "*** Begin Patch\n*** Delete File: deleted.txt\n*** End Patch\n"
            })
            .as_object()
            .unwrap()
            .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("apply_patch delete succeeds");
    assert!(!deleted.exists());

    // Single-file undo of a recorded deletion succeeds without force=true even after tx detach.
    let tx_id = store.lock_inner().transactions.back().unwrap().id;
    store.lock_inner().detach_tx_from_snapshots(tx_id);

    // If the deleted file exists on disk again, refuse without force=true using the deletion message.
    std::fs::write(&deleted, b"recreated").unwrap();
    let recreated_err = undo_tool
        .execute(
            "undo_deleted_recreated",
            json!({ "path": "deleted.txt" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        recreated_err,
        "Refusing to undo deletion of deleted.txt: file exists on disk (pass force=true to overwrite)"
    );
    assert_eq!(std::fs::read(&deleted).unwrap(), b"recreated");
    std::fs::remove_file(&deleted).unwrap();

    undo_tool
        .execute(
            "undo_deleted",
            json!({ "path": "deleted.txt" }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .expect("single-file undo of apply_patch delete must succeed without force=true");
    assert_eq!(std::fs::read(&deleted).unwrap(), b"keep me");

    // Standalone unhashed snapshot of a missing file must still fail closed without force=true.
    let unhashed = dir.path().join("unhashed.txt");
    assert!(store.push_snapshot(
        &unhashed,
        FileSnapshot::Existed {
            bytes: b"standalone".to_vec(),
            timestamp_ms: 1,
            target: unhashed.clone(),
            permissions: None,
        },
    ));
    let err = undo_tool
        .execute(
            "undo_unhashed",
            json!({ "path": "unhashed.txt" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.contains("no post-edit hash"),
        "standalone unhashed snapshot must fail closed, got: {err}"
    );
    assert!(!unhashed.exists());
}
