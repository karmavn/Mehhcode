#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use mehh_coding_agent::permissions::{PermissionAction, PermissionRule, PermissionStore};
use mehh_coding_agent::tool_inspection::{InspectionVerdict, ToolInspectionContext};
use std::path::PathBuf;

#[test]
fn test_permission_store_evaluates_exact_and_prefix_rules() {
    let rules = vec![
        PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: Some("git status".to_string()),
            path_glob: None,
            action: PermissionAction::AlwaysAllow,
        },
        PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: Some("rm ".to_string()),
            path_glob: None,
            action: PermissionAction::NeverAllow,
        },
        PermissionRule {
            tool_name: "edit".to_string(),
            arg_prefix: None,
            path_glob: Some("**/*.rs".to_string()),
            action: PermissionAction::AskBefore,
        },
    ];

    let store = PermissionStore::new(rules, None);

    // Test git status -> AlwaysAllow
    let mut args1 = serde_json::Map::new();
    args1.insert("command".to_string(), serde_json::json!("git status -s"));
    let ctx1 = ToolInspectionContext {
        tool_call_id: "c1".to_string(),
        tool_name: "bash".to_string(),
        args: args1,
        is_read_only: Some(false),
        cwd: PathBuf::from("."),
        origin: None,
    };
    assert_eq!(store.evaluate(&ctx1), Some(InspectionVerdict::Allow));

    // Test rm -> NeverAllow
    let mut args2 = serde_json::Map::new();
    args2.insert("command".to_string(), serde_json::json!("rm -f dummy.txt"));
    let ctx2 = ToolInspectionContext {
        tool_call_id: "c2".to_string(),
        tool_name: "bash".to_string(),
        args: args2,
        is_read_only: Some(false),
        cwd: PathBuf::from("."),
        origin: None,
    };
    assert!(matches!(
        store.evaluate(&ctx2),
        Some(InspectionVerdict::Deny { .. })
    ));

    // Test edit on .rs -> AskBefore
    let mut args3 = serde_json::Map::new();
    args3.insert("path".to_string(), serde_json::json!("src/main.rs"));
    let ctx3 = ToolInspectionContext {
        tool_call_id: "c3".to_string(),
        tool_name: "edit".to_string(),
        args: args3,
        is_read_only: Some(false),
        cwd: PathBuf::from("."),
        origin: None,
    };
    assert!(matches!(
        store.evaluate(&ctx3),
        Some(InspectionVerdict::RequireApproval { .. })
    ));

    // Test unmatching tool -> None (falls through)
    let ctx4 = ToolInspectionContext {
        tool_call_id: "c4".to_string(),
        tool_name: "read".to_string(),
        args: serde_json::Map::new(),
        is_read_only: Some(true),
        cwd: PathBuf::from("."),
        origin: None,
    };
    assert_eq!(store.evaluate(&ctx4), None);
}

#[tokio::test]
async fn test_permission_store_add_rule_persists_to_file() {
    let temp_dir = std::env::temp_dir().join(format!(
        "mehh_perm_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let perm_file = temp_dir.join("permissions.json");

    let mut store = PermissionStore::new(Vec::new(), Some(perm_file.clone()));
    let new_rule = PermissionRule {
        tool_name: "custom_tool".to_string(),
        arg_prefix: None,
        path_glob: None,
        action: PermissionAction::AlwaysAllow,
    };

    store.add_rule(new_rule.clone()).unwrap();
    assert_eq!(store.rules().len(), 1);
    assert!(perm_file.exists());

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_permission_store_apply_patch_and_undo_edit_multi_target_folding() {
    use mehh_agent::AgentTool;
    use mehh_coding_agent::tool_inspection::UndoStoreSlot;
    use mehh_tools::{EditUndoStore, WriteTool};
    use std::sync::{Arc, RwLock};
    use tokio_util::sync::CancellationToken;

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let _guard = TempDirGuard(std::env::temp_dir().join(format!(
        "mehh_perm_multi_{}_{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    )));
    let temp_dir = &_guard.0;
    std::fs::create_dir_all(temp_dir.join("src")).unwrap();
    std::fs::create_dir_all(temp_dir.join("docs")).unwrap();
    std::fs::create_dir_all(temp_dir.join("secrets")).unwrap();
    std::fs::write(temp_dir.join("src/a.rs"), "a\n").unwrap();
    std::fs::write(temp_dir.join("src/b.rs"), "b\n").unwrap();
    std::fs::write(temp_dir.join("docs/d.md"), "d\n").unwrap();
    std::fs::write(temp_dir.join("secrets/s.txt"), "s\n").unwrap();

    let store = PermissionStore::new(
        vec![
            PermissionRule {
                tool_name: "apply_patch".to_string(),
                arg_prefix: None,
                path_glob: Some("src/**".to_string()),
                action: PermissionAction::AlwaysAllow,
            },
            PermissionRule {
                tool_name: "apply_patch".to_string(),
                arg_prefix: None,
                path_glob: Some("docs/**".to_string()),
                action: PermissionAction::AskBefore,
            },
            PermissionRule {
                tool_name: "apply_patch".to_string(),
                arg_prefix: None,
                path_glob: Some("secrets/**".to_string()),
                action: PermissionAction::NeverAllow,
            },
        ],
        None,
    );

    let mk_ctx = |tool: &str, args: serde_json::Value| ToolInspectionContext {
        tool_call_id: "c_multi".to_string(),
        tool_name: tool.to_string(),
        args: args.as_object().unwrap().clone(),
        is_read_only: Some(false),
        cwd: temp_dir.clone(),
        origin: None,
    };

    // 1. Malformed apply_patch -> Some(Deny).
    assert!(matches!(
        store.evaluate_with_undo_store(&mk_ctx("apply_patch", serde_json::json!({ "patch": "bad" })), None),
        Some(InspectionVerdict::Deny { .. })
    ));

    // 2. AskBefore on Hunk #1 + NeverAllow on Hunk #2 -> Some(Deny).
    let ask_plus_deny = concat!(
        "*** Begin Patch\n",
        "*** Update File: docs/d.md\n",
        "@@\n",
        "-d\n",
        "+d2\n",
        "*** Update File: secrets/s.txt\n",
        "@@\n",
        "-s\n",
        "+s2\n",
        "*** End Patch\n",
    );
    assert!(matches!(
        store.evaluate_with_undo_store(
            &mk_ctx("apply_patch", serde_json::json!({ "patch": ask_plus_deny })),
            None
        ),
        Some(InspectionVerdict::Deny { .. })
    ));

    // 3. AlwaysAllow on Hunk #1 + AskBefore on Hunk #2 -> Some(RequireApproval { preview: Some(...) }).
    let allow_plus_ask = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "@@\n",
        "-a\n",
        "+a2\n",
        "*** Update File: docs/d.md\n",
        "@@\n",
        "-d\n",
        "+d2\n",
        "*** End Patch\n",
    );
    match store.evaluate_with_undo_store(
        &mk_ctx("apply_patch", serde_json::json!({ "patch": allow_plus_ask })),
        None,
    ) {
        Some(InspectionVerdict::RequireApproval { preview, .. }) => {
            let p = preview.expect("multi-file preview expected");
            assert!(p.contains("src/a.rs") && p.contains("docs/d.md"), "got: {p}");
        }
        other => panic!("expected RequireApproval, got {other:?}"),
    }

    // 4. AlwaysAllow on Hunk #1 + unmatched Hunk #2 -> None.
    std::fs::write(temp_dir.join("unmatched.txt"), "u\n").unwrap();
    let allow_plus_none = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "@@\n",
        "-a\n",
        "+a2\n",
        "*** Update File: unmatched.txt\n",
        "@@\n",
        "-u\n",
        "+u2\n",
        "*** End Patch\n",
    );
    assert_eq!(
        store.evaluate_with_undo_store(
            &mk_ctx("apply_patch", serde_json::json!({ "patch": allow_plus_none })),
            None
        ),
        None
    );

    // 5. All hunks matched by AlwaysAllow -> Some(Allow).
    let all_allow = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "@@\n",
        "-a\n",
        "+a2\n",
        "*** Update File: src/b.rs\n",
        "@@\n",
        "-b\n",
        "+b2\n",
        "*** End Patch\n",
    );
    assert_eq!(
        store.evaluate_with_undo_store(
            &mk_ctx("apply_patch", serde_json::json!({ "patch": all_allow })),
            None
        ),
        Some(InspectionVerdict::Allow)
    );

    // 6. undo_edit omitted path with undo_store: None -> Some(Deny).
    let undo_ctx = mk_ctx("undo_edit", serde_json::json!({}));
    assert!(matches!(
        store.evaluate_with_undo_store(&undo_ctx, None),
        Some(InspectionVerdict::Deny { .. })
    ));

    // 7. Attached empty UndoStoreSlot: blanket NeverAllow denies, path_glob AlwaysAllow returns None.
    let undo_store = Arc::new(EditUndoStore::new());
    let slot: UndoStoreSlot = Arc::new(RwLock::new(Some(undo_store.clone())));
    let blanket_deny_undo = PermissionStore::new(
        vec![PermissionRule {
            tool_name: "undo_edit".to_string(),
            arg_prefix: None,
            path_glob: None,
            action: PermissionAction::NeverAllow,
        }],
        None,
    );
    assert!(matches!(
        blanket_deny_undo.evaluate_with_undo_store(&undo_ctx, Some(&slot)),
        Some(InspectionVerdict::Deny { .. })
    ));

    let src_allow_undo = PermissionStore::new(
        vec![PermissionRule {
            tool_name: "undo_edit".to_string(),
            arg_prefix: None,
            path_glob: Some("src/**".to_string()),
            action: PermissionAction::AlwaysAllow,
        }],
        None,
    );
    assert_eq!(
        src_allow_undo.evaluate_with_undo_store(&undo_ctx, Some(&slot)),
        None
    );

    // Once a real src/ edit is recorded, src/** AlwaysAllow matches it -> Some(Allow).
    WriteTool::new(temp_dir.clone())
        .with_undo_store(undo_store)
        .execute(
            "w_src",
            serde_json::json!({ "path": "src/a.rs", "content": "a2\n" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        src_allow_undo.evaluate_with_undo_store(&undo_ctx, Some(&slot)),
        Some(InspectionVerdict::Allow)
    );
}

