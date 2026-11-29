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
