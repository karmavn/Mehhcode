use std::sync::Arc;
use mehh_tools::{EditTool, EditUndoStore, UndoEditTool};
use mehh_agent::AgentTool;

#[tokio::test]
async fn test_undo_edit_preserves_bom_and_crlf() {
    let temp_dir = std::env::temp_dir().join(format!(
        "mehh_test_undo_edit_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let file_path = temp_dir.join("crlf_bom.txt");

    // Original file with UTF-8 BOM and CRLF
    let original_bytes = b"\xEF\xBB\xBFline1\r\nline2\r\n";
    std::fs::write(&file_path, original_bytes).unwrap();

    let undo_store = Arc::new(EditUndoStore::new());
    let edit_tool = EditTool::new(temp_dir.clone()).with_undo_store(undo_store.clone());
    let undo_tool = UndoEditTool::new(temp_dir.clone(), undo_store);

    // Apply edit
    let mut edit_args = serde_json::Map::new();
    edit_args.insert("path".to_string(), serde_json::json!("crlf_bom.txt"));
    edit_args.insert("oldText".to_string(), serde_json::json!("line2"));
    edit_args.insert("newText".to_string(), serde_json::json!("line2_edited"));
    edit_tool
        .execute(
            "call_edit",
            edit_args,
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    // Rollback with undo_edit
    let mut undo_args = serde_json::Map::new();
    undo_args.insert("path".to_string(), serde_json::json!("crlf_bom.txt"));
    undo_tool
        .execute(
            "call_undo",
            undo_args,
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    let restored_bytes = std::fs::read(&file_path).unwrap();
    assert_eq!(
        restored_bytes, original_bytes,
        "exact BOM and CRLF must be restored"
    );

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_undo_edit_reverts_newly_created_file() {
    let temp_dir = std::env::temp_dir().join(format!(
        "mehh_test_undo_create_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let file_path = temp_dir.join("created.txt");

    let undo_store = Arc::new(EditUndoStore::new());
    let write_tool = mehh_tools::WriteTool::new(temp_dir.clone()).with_undo_store(undo_store.clone());
    let undo_tool = UndoEditTool::new(temp_dir.clone(), undo_store);

    assert!(!file_path.exists());

    // Create file via write_tool
    let mut write_args = serde_json::Map::new();
    write_args.insert("path".to_string(), serde_json::json!("created.txt"));
    write_args.insert("content".to_string(), serde_json::json!("brand new content"));
    write_tool
        .execute(
            "call_write",
            write_args,
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    assert!(file_path.exists());

    // Revert creation via undo_edit
    let mut undo_args = serde_json::Map::new();
    undo_args.insert("path".to_string(), serde_json::json!("created.txt"));
    undo_tool
        .execute(
            "call_undo",
            undo_args,
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    assert!(!file_path.exists(), "newly created file should be deleted on rollback");

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_undo_edit_order_sync_and_cleanup() {
    let store = EditUndoStore::new();
    let path = std::path::Path::new("dummy.txt");

    assert!(!store.has_snapshot(path));

    store.push_snapshot(
        path,
        mehh_tools::undo_edit::FileSnapshot::Existed {
            bytes: b"v1".to_vec(),
            timestamp_ms: 1000,
            target: path.to_path_buf(),
        },
    );
    assert!(store.has_snapshot(path));

    let popped = store.pop_snapshot(path);
    assert!(popped.is_some());
    assert!(!store.has_snapshot(path));
}

#[tokio::test]
async fn undo_edit_tool_supports_last_tx_rejects_conflicting_args_and_enforces_inspected_targets()
{
    struct Guard(std::path::PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let temp_dir = std::env::temp_dir().join(format!(
        "mehh_test_undo_last_tx_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let _cleanup = Guard(temp_dir.clone());

    let undo_store = Arc::new(EditUndoStore::new());
    let write_tool = mehh_tools::WriteTool::new(temp_dir.clone()).with_undo_store(undo_store.clone());
    let edit_tool = EditTool::new(temp_dir.clone()).with_undo_store(undo_store.clone());
    let undo_tool = UndoEditTool::new(temp_dir.clone(), undo_store.clone());
    let cancel = tokio_util::sync::CancellationToken::new();

    // 1. Real WriteTool -> EditTool -> UndoEditTool {} -> UndoEditTool { scope: "last_tx" }
    write_tool
        .execute(
            "w1",
            serde_json::json!({ "path": "app.rs", "content": "v1\n" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    edit_tool
        .execute(
            "e1",
            serde_json::json!({ "path": "app.rs", "oldText": "v1", "newText": "v2" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(temp_dir.join("app.rs")).unwrap(), "v2\n");

    undo_tool
        .execute("u1", serde_json::Map::new(), cancel.clone(), None)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(temp_dir.join("app.rs")).unwrap(), "v1\n");

    undo_tool
        .execute(
            "u2",
            serde_json::json!({ "scope": "last_tx" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    assert!(!temp_dir.join("app.rs").exists());

    // 2. Reject conflicting/invalid argument combinations.
    assert!(undo_tool
        .execute(
            "bad1",
            serde_json::json!({ "path": "a.txt", "scope": "last_tx" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .is_err());
    assert!(undo_tool
        .execute(
            "bad2",
            serde_json::json!({ "scope": "file" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .is_err());
    assert!(undo_tool
        .execute(
            "bad3",
            serde_json::json!({ "scope": "bogus" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .is_err());

    // 3. Enforce INSPECTED_TARGETS_ARG fail-closed semantics on last_tx undo.
    write_tool
        .execute(
            "w2",
            serde_json::json!({ "path": "b.rs", "content": "b_v1\n" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    edit_tool
        .execute(
            "e2",
            serde_json::json!({ "path": "b.rs", "oldText": "b_v1", "newText": "b_v2" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();

    let (_tx_id, targets) = undo_store
        .peek_last_transaction_targets()
        .expect("expected edit transaction targets");
    assert_eq!(targets.len(), 1);
    let target_key = targets[0].queue_key.clone();
    let target_path = targets[0].recorded_target.clone();

    for malformed in [
        serde_json::json!("bad"),
        serde_json::json!({ "k": 123 }),
        serde_json::json!({ "k": "" }),
        serde_json::json!({}),
        serde_json::json!({ "wrong_key": target_path.to_string_lossy() }),
        serde_json::json!({ &target_key: temp_dir.join("other.rs").to_string_lossy() }),
    ] {
        let mut p = serde_json::json!({ "scope": "last_tx" })
            .as_object()
            .unwrap()
            .clone();
        p.insert(mehh_agent::INSPECTED_TARGETS_ARG.to_string(), malformed);
        assert!(
            undo_tool.execute("u_bad_target", p, cancel.clone(), None).await.is_err(),
            "malformed/mismatched INSPECTED_TARGETS_ARG must fail closed"
        );
        assert_eq!(std::fs::read_to_string(temp_dir.join("b.rs")).unwrap(), "b_v2\n");
    }

    for bad_entry in [
        serde_json::json!({ "": target_path.to_string_lossy() }),
        serde_json::json!({ &target_key: "   " }),
    ] {
        let mut p = serde_json::json!({ "scope": "last_tx" })
            .as_object()
            .unwrap()
            .clone();
        p.insert(mehh_agent::INSPECTED_TARGETS_ARG.to_string(), bad_entry);
        let err = undo_tool
            .execute("u_bad_entry", p, cancel.clone(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("Malformed inspected target"),
            "empty key or whitespace-only target must fail closed in parse_inspected_targets, got: {err}"
        );
    }

    let mut valid_p = serde_json::json!({ "scope": "last_tx" })
        .as_object()
        .unwrap()
        .clone();
    valid_p.insert(
        mehh_agent::INSPECTED_TARGETS_ARG.to_string(),
        serde_json::json!({ target_key: target_path.to_string_lossy() }),
    );
    undo_tool
        .execute("u_ok_target", valid_p, cancel.clone(), None)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(temp_dir.join("b.rs")).unwrap(), "b_v1\n");

    // 4. Single-file undo_edit({ path }) still works after EditTool.
    edit_tool
        .execute(
            "e3",
            serde_json::json!({ "path": "b.rs", "oldText": "b_v1", "newText": "b_v3" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    undo_tool
        .execute(
            "u_single",
            serde_json::json!({ "path": "b.rs" })
                .as_object()
                .unwrap()
                .clone(),
            cancel,
            None,
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(temp_dir.join("b.rs")).unwrap(), "b_v1\n");
}

#[tokio::test]
async fn single_file_undo_refuses_move_without_deleting_file_and_preserves_last_tx() {
    struct Guard(std::path::PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let temp_dir = std::env::temp_dir().join(format!(
        "mehh_test_undo_move_guard_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(temp_dir.join("sub")).unwrap();
    let _cleanup = Guard(temp_dir.clone());
    std::fs::write(temp_dir.join("sub/old.rs"), "fn moved() {}\n").unwrap();

    let undo_store = Arc::new(EditUndoStore::new());
    let patch_tool =
        mehh_tools::ApplyPatchTool::new(temp_dir.clone()).with_undo_store(undo_store.clone());
    let undo_tool = UndoEditTool::new(temp_dir.clone(), undo_store.clone());
    let cancel = tokio_util::sync::CancellationToken::new();

    let patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: sub/old.rs\n",
        "*** Move to: sub/new.rs\n",
        "@@\n",
        "-fn moved() {}\n",
        "+fn moved_v2() {}\n",
        "*** End Patch\n",
    );
    patch_tool
        .execute(
            "p1",
            serde_json::json!({ "patch": patch })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    assert!(!temp_dir.join("sub/old.rs").exists());
    assert!(temp_dir.join("sub/new.rs").exists());

    // Single-file undo on destination or source of a move must fail closed without deleting or consuming tx.
    for path in ["sub/new.rs", "sub/old.rs"] {
        let err = undo_tool
            .execute(
                "u_single_move",
                serde_json::json!({ "path": path })
                    .as_object()
                    .unwrap()
                    .clone(),
                cancel.clone(),
                None,
            )
            .await
            .expect_err("single-file undo_edit on a move endpoint must fail closed");
        assert!(
            err.contains("last_tx"),
            "error should guide caller to scope=\"last_tx\", got: {err}"
        );
        assert!(
            temp_dir.join("sub/new.rs").exists(),
            "sub/new.rs must NOT be deleted when single-file undo refuses"
        );
        assert!(
            undo_store.has_transaction(),
            "RevertMove transaction must remain intact after single-file refusal"
        );
    }

    // If a newer unrelated transaction exists after the move, single-file refusal must warn
    // that newer transactions will be reverted first by scope="last_tx" rather than claiming
    // scope="last_tx" reverts this move directly.
    let write_tool = mehh_tools::WriteTool::new(temp_dir.clone()).with_undo_store(undo_store.clone());
    write_tool
        .execute(
            "w_after_move",
            serde_json::json!({ "path": "sub/other.rs", "content": "other\n" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    let stale_err = undo_tool
        .execute(
            "u_single_move_stale",
            serde_json::json!({ "path": "sub/new.rs" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .expect_err("single-file undo_edit on a non-top move must fail closed");
    assert!(
        stale_err.contains("newer"),
        "non-latest move hint must warn about newer transactions ahead of it, got: {stale_err}"
    );
    // Revert the newer write transaction first, then revert the move transaction.
    undo_tool
        .execute(
            "u_other",
            serde_json::json!({ "scope": "last_tx" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    assert!(!temp_dir.join("sub/other.rs").exists());

    // Subsequent scope="last_tx" undo atomically restores sub/old.rs and deletes sub/new.rs.
    undo_tool
        .execute(
            "u_tx",
            serde_json::json!({ "scope": "last_tx" })
                .as_object()
                .unwrap()
                .clone(),
            cancel,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(temp_dir.join("sub/old.rs")).unwrap(),
        "fn moved() {}\n"
    );
    assert!(!temp_dir.join("sub/new.rs").exists());
}

#[tokio::test]
async fn single_file_undo_after_evicted_move_tx_reports_evicted_and_guards_boundary() {
    struct Guard(std::path::PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let temp_dir = std::env::temp_dir().join(format!(
        "mehh_test_undo_evicted_move_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(temp_dir.join("sub")).unwrap();
    let _cleanup = Guard(temp_dir.clone());

    let undo_store = Arc::new(EditUndoStore::new());
    let write_tool = mehh_tools::WriteTool::new(temp_dir.clone()).with_undo_store(undo_store.clone());
    let edit_tool = EditTool::new(temp_dir.clone()).with_undo_store(undo_store.clone());
    let patch_tool =
        mehh_tools::ApplyPatchTool::new(temp_dir.clone()).with_undo_store(undo_store.clone());
    let undo_tool = UndoEditTool::new(temp_dir.clone(), undo_store.clone());
    let cancel = tokio_util::sync::CancellationToken::new();

    // Create dst.txt, delete it via apply_patch, create src.txt, then move src.txt -> dst.txt.
    // Wait until move tx is detached by invalidating src.txt (simulating eviction of move tx
    // while keeping dst.txt's snapshot history), then verify dst.txt cannot fall through to pre-move
    // snapshots and does not falsely instruct `scope="last_tx"`.
    write_tool
        .execute(
            "w_dst",
            serde_json::json!({ "path": "sub/dst.txt", "content": "old_dst\n" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    patch_tool
        .execute(
            "del_dst",
            serde_json::json!({
                "patch": "*** Begin Patch\n*** Delete File: sub/dst.txt\n*** End Patch\n"
            })
            .as_object()
            .unwrap()
            .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    write_tool
        .execute(
            "w_src",
            serde_json::json!({ "path": "sub/src.txt", "content": "from_src\n" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    patch_tool
        .execute(
            "mv_src",
            serde_json::json!({
                "patch": "*** Begin Patch\n*** Update File: sub/src.txt\n*** Move to: sub/dst.txt\n@@\n-from_src\n+moved_body\n*** End Patch\n"
            })
            .as_object()
            .unwrap()
            .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();

    // Invalidate src.txt to detach/remove the move transaction while dst.txt remains on disk.
    undo_store.invalidate_file(&temp_dir.join("sub/src.txt"));

    let err = undo_tool
        .execute(
            "u_detached",
            serde_json::json!({ "path": "sub/dst.txt" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .expect_err("detached MoveEndpoint must still block crossing move boundary");
    assert!(
        !err.contains("last_tx") && !err.contains("newer"),
        "evicted/detached move must not instruct impossible scope=\"last_tx\", got: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(temp_dir.join("sub/dst.txt")).unwrap(),
        "moved_body\n",
        "moved destination must stay intact"
    );

    // Subsequent edits after the detached move remain single-file undoable back to moved_body.
    edit_tool
        .execute(
            "e_post",
            serde_json::json!({
                "path": "sub/dst.txt",
                "oldText": "moved_body",
                "newText": "post_edit"
            })
            .as_object()
            .unwrap()
            .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    undo_tool
        .execute(
            "u_post",
            serde_json::json!({ "path": "sub/dst.txt" })
                .as_object()
                .unwrap()
                .clone(),
            cancel.clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(temp_dir.join("sub/dst.txt")).unwrap(),
        "moved_body\n"
    );

    // Once reverted back to moved_body, repeating single-file undo hits the boundary again without falling through.
    let err2 = undo_tool
        .execute(
            "u_detached_2",
            serde_json::json!({ "path": "sub/dst.txt" })
                .as_object()
                .unwrap()
                .clone(),
            cancel,
            None,
        )
        .await
        .expect_err("must remain blocked at detached move boundary");
    assert!(!err2.contains("last_tx") && !err2.contains("newer"));
    assert_eq!(
        std::fs::read_to_string(temp_dir.join("sub/dst.txt")).unwrap(),
        "moved_body\n"
    );
}

#[tokio::test]
async fn undo_transaction_handles_overlapping_move_create_and_chained_moves() {
    use mehh_tools::{UndoOp, file_mutation_queue::get_mutation_queue_key, core::context::PathPolicy};

    let temp_dir = std::env::temp_dir().join(format!(
        "mehh_test_undo_overlap_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let store = EditUndoStore::new();

    // Case 1: rename old.rs -> old_impl.rs AND create new old.rs in the same transaction.
    let old_path = temp_dir.join("old.rs");
    let impl_path = temp_dir.join("old_impl.rs");
    std::fs::write(&impl_path, b"orig old body").unwrap();
    std::fs::write(&old_path, b"new facade body").unwrap();
    assert!(store.push_transaction(
        "rename+recreate".to_string(),
        vec![
            UndoOp::RevertMove {
                from_key: get_mutation_queue_key(&old_path),
                to_key: get_mutation_queue_key(&impl_path),
                from_path: old_path.clone(),
                to_path: impl_path.clone(),
                from_target: old_path.clone(),
                to_target: impl_path.clone(),
                pre_bytes: Arc::from(b"orig old body".as_slice()),
                post_hash: mehh_ai::sha256_bytes(b"orig old body"),
            },
            UndoOp::DeleteCreated {
                queue_key: get_mutation_queue_key(&old_path),
                path: old_path.clone(),
                target: old_path.clone(),
                post_hash: mehh_ai::sha256_bytes(b"new facade body"),
            },
        ],
    ));
    store
        .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
        .await
        .expect("undo overlapping move+create must succeed without force");
    assert_eq!(std::fs::read(&old_path).unwrap(), b"orig old body");
    assert!(!impl_path.exists(), "moved copy must be removed after undo");

    // Case 2: chained B -> C then A -> B in one transaction.
    let a = temp_dir.join("a.rs");
    let b = temp_dir.join("b.rs");
    let c = temp_dir.join("c.rs");
    let _ = std::fs::remove_file(&old_path);
    std::fs::write(&b, b"orig_a").unwrap();
    std::fs::write(&c, b"orig_b").unwrap();
    assert!(store.push_transaction(
        "chained moves".to_string(),
        vec![
            UndoOp::RevertMove {
                from_key: get_mutation_queue_key(&b),
                to_key: get_mutation_queue_key(&c),
                from_path: b.clone(),
                to_path: c.clone(),
                from_target: b.clone(),
                to_target: c.clone(),
                pre_bytes: Arc::from(b"orig_b".as_slice()),
                post_hash: mehh_ai::sha256_bytes(b"orig_b"),
            },
            UndoOp::RevertMove {
                from_key: get_mutation_queue_key(&a),
                to_key: get_mutation_queue_key(&b),
                from_path: a.clone(),
                to_path: b.clone(),
                from_target: a.clone(),
                to_target: b.clone(),
                pre_bytes: Arc::from(b"orig_a".as_slice()),
                post_hash: mehh_ai::sha256_bytes(b"orig_a"),
            },
        ],
    ));
    store
        .undo_last_transaction(&PathPolicy::Unrestricted, false, None)
        .await
        .expect("undo chained move must succeed without force");
    assert_eq!(std::fs::read(&a).unwrap(), b"orig_a");
    assert_eq!(std::fs::read(&b).unwrap(), b"orig_b");
    assert!(!c.exists(), "chained move destination c.rs must be removed");

    let _ = std::fs::remove_dir_all(&temp_dir);
}
