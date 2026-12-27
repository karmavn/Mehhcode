#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use mehh_coding_agent::permissions::{PermissionAction, PermissionRule, PermissionStore};
use mehh_coding_agent::tool_inspection::{
    InspectionVerdict, PermissionMode, ToolInspectionContext, ToolInspectionManager,
};
use std::path::PathBuf;

struct TestDir(PathBuf);

impl TestDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mehh_integ_{prefix}_{}_{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn test_security_inspector_blocks_mehh_metadata_edits() {
    let cwd = std::env::current_dir().unwrap();
    let mgr = ToolInspectionManager::new_with_store(
        PermissionMode::Auto,
        cwd.clone(),
        PermissionStore::default(),
    );

    let mut args = serde_json::Map::new();
    args.insert("path".to_string(), serde_json::json!(".mehh/settings.json"));

    let ctx = ToolInspectionContext {
        tool_call_id: "call_1".to_string(),
        tool_name: "edit".to_string(),
        args,
        is_read_only: Some(false),
        cwd,
        origin: None,
    };

    let verdict = mgr.inspect(&ctx).await;
    assert!(matches!(verdict, InspectionVerdict::Deny { .. }));
}

#[tokio::test]
async fn test_security_inspector_blocks_dangerous_bash_commands() {
    let cwd = std::env::current_dir().unwrap();
    let mgr = ToolInspectionManager::new_with_store(
        PermissionMode::Auto,
        cwd.clone(),
        PermissionStore::default(),
    );

    let mut args = serde_json::Map::new();
    args.insert("command".to_string(), serde_json::json!("rm -rf /"));

    let ctx = ToolInspectionContext {
        tool_call_id: "call_2".to_string(),
        tool_name: "bash".to_string(),
        args,
        is_read_only: Some(false),
        cwd,
        origin: None,
    };

    let verdict = mgr.inspect(&ctx).await;
    assert!(matches!(verdict, InspectionVerdict::Deny { .. }));
}

#[tokio::test]
async fn test_permission_inspector_smart_approve_allows_safe_and_requires_approval_on_edit() {
    let cwd = std::env::current_dir().unwrap();
    let mgr = ToolInspectionManager::new_with_store(
        PermissionMode::SmartApprove,
        cwd.clone(),
        PermissionStore::default(),
    );

    // read tool -> Allow
    let mut read_args = serde_json::Map::new();
    read_args.insert("path".to_string(), serde_json::json!("src/lib.rs"));
    let read_ctx = ToolInspectionContext {
        tool_call_id: "call_read".to_string(),
        tool_name: "read".to_string(),
        args: read_args,
        is_read_only: Some(true),
        cwd: cwd.clone(),
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&read_ctx).await,
        InspectionVerdict::Allow
    ));

    // edit tool -> RequireApproval
    let mut edit_args = serde_json::Map::new();
    edit_args.insert("path".to_string(), serde_json::json!("src/lib.rs"));
    let edit_ctx = ToolInspectionContext {
        tool_call_id: "call_edit".to_string(),
        tool_name: "edit".to_string(),
        args: edit_args,
        is_read_only: Some(false),
        cwd: cwd.clone(),
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&edit_ctx).await,
        InspectionVerdict::RequireApproval { .. }
    ));

    // safe command -> Allow
    let mut safe_bash = serde_json::Map::new();
    safe_bash.insert("command".to_string(), serde_json::json!("git status"));
    let bash_ctx = ToolInspectionContext {
        tool_call_id: "call_bash".to_string(),
        tool_name: "bash".to_string(),
        args: safe_bash,
        is_read_only: Some(false),
        cwd,
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&bash_ctx).await,
        InspectionVerdict::Allow
    ));
}

#[tokio::test]
async fn test_repetition_inspector_triggers_after_three_repeats() {
    let cwd = std::env::current_dir().unwrap();
    let mgr = ToolInspectionManager::new_with_store(
        PermissionMode::Auto,
        cwd.clone(),
        PermissionStore::default(),
    );

    let mut args = serde_json::Map::new();
    args.insert("command".to_string(), serde_json::json!("git status"));

    let ctx = ToolInspectionContext {
        tool_call_id: "call_repeat".to_string(),
        tool_name: "bash".to_string(),
        args,
        is_read_only: Some(false),
        cwd,
        origin: None,
    };

    assert!(matches!(mgr.inspect(&ctx).await, InspectionVerdict::Allow));
    assert!(matches!(mgr.inspect(&ctx).await, InspectionVerdict::Allow));
    assert!(matches!(mgr.inspect(&ctx).await, InspectionVerdict::Allow));
    assert!(matches!(
        mgr.inspect(&ctx).await,
        InspectionVerdict::Deny { .. }
    ));
}

#[tokio::test]
async fn test_security_inspector_outside_cwd_requires_approval_even_in_auto_mode() {
    let cwd = std::env::current_dir().unwrap();
    let mgr = ToolInspectionManager::new_with_store(
        PermissionMode::Auto,
        cwd.clone(),
        PermissionStore::default(),
    );

    // Inside cwd in Auto mode -> Allow
    let mut inside_args = serde_json::Map::new();
    inside_args.insert("path".to_string(), serde_json::json!("src/main.rs"));
    let inside_ctx = ToolInspectionContext {
        tool_call_id: "call_inside".to_string(),
        tool_name: "edit".to_string(),
        args: inside_args,
        is_read_only: Some(false),
        cwd: cwd.clone(),
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&inside_ctx).await,
        InspectionVerdict::Allow
    ));

    // Outside cwd in Auto mode -> RequireApproval
    let mut outside_args = serde_json::Map::new();
    outside_args.insert(
        "path".to_string(),
        serde_json::json!("../outside_secret.txt"),
    );
    let outside_ctx = ToolInspectionContext {
        tool_call_id: "call_outside".to_string(),
        tool_name: "edit".to_string(),
        args: outside_args,
        is_read_only: Some(false),
        cwd,
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&outside_ctx).await,
        InspectionVerdict::RequireApproval { .. }
    ));
}

#[tokio::test]
async fn test_smart_approve_requires_confirmation_for_cargo_build_and_file_readers() {
    let cwd = std::env::current_dir().unwrap();
    let mgr = ToolInspectionManager::new_with_store(
        PermissionMode::SmartApprove,
        cwd.clone(),
        PermissionStore::default(),
    );

    for (tool, cmd) in [
        ("bash", "cargo check"),
        ("bash", "cargo clippy"),
        ("bash", "cargo test"),
        ("bash", "cat /etc/passwd"),
        ("powershell", "Select-String -Path secret.txt -Pattern key"),
    ] {
        let mut args = serde_json::Map::new();
        args.insert("command".to_string(), serde_json::json!(cmd));
        let ctx = ToolInspectionContext {
            tool_call_id: format!("call_{cmd}"),
            tool_name: tool.to_string(),
            args,
            is_read_only: Some(false),
            cwd: cwd.clone(),
            origin: None,
        };
        let verdict = mgr.inspect(&ctx).await;
        assert!(
            matches!(verdict, InspectionVerdict::RequireApproval { .. }),
            "SmartApprove must require confirmation for '{cmd}', got {verdict:?}"
        );
    }
}

#[tokio::test]
async fn test_permission_store_bom_fail_closed_and_workspace_deny_isolation() {
    let dir = TestDir::new("perm_bom_ws");
    let global_path = dir.path().join("global-permissions.json");
    let ws_path = dir.path().join("ws-permissions.json");

    // BOM-prefixed valid JSON loads cleanly, and workspace AlwaysAllow is ignored.
    std::fs::write(
        &global_path,
        "\u{feff}{\"rules\":[{\"tool_name\":\"bash\",\"action\":\"never_allow\"}]}",
    )
    .unwrap();
    std::fs::write(
        &ws_path,
        "\u{feff}{\"rules\":[{\"tool_name\":\"read\",\"action\":\"never_allow\"},{\"tool_name\":\"bash\",\"action\":\"always_allow\"}]}",
    )
    .unwrap();

    let mut store = PermissionStore::load_from_paths(&global_path, Some(&ws_path)).unwrap();
    assert_eq!(store.workspace_deny_rules().len(), 1);
    assert!(store
        .add_session_rule(PermissionRule {
            tool_name: "bash".to_string(),
            arg_prefix: Some("git status".to_string()),
            path_glob: None,
            action: PermissionAction::AlwaysAllow,
        })
        .is_ok());
    assert!(store
        .add_session_rule(PermissionRule {
            tool_name: "read".to_string(),
            arg_prefix: None,
            path_glob: None,
            action: PermissionAction::AlwaysAllow,
        })
        .is_ok());

    let mgr = ToolInspectionManager::new_with_store(
        PermissionMode::Auto,
        dir.path().to_path_buf(),
        store,
    );

    let mut bash_args = serde_json::Map::new();
    bash_args.insert("command".to_string(), serde_json::json!("git status"));
    let bash_ctx = ToolInspectionContext {
        tool_call_id: "c_bash".to_string(),
        tool_name: "bash".to_string(),
        args: bash_args,
        is_read_only: Some(false),
        cwd: dir.path().to_path_buf(),
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&bash_ctx).await,
        InspectionVerdict::Deny { .. }
    ));

    let mut read_args = serde_json::Map::new();
    read_args.insert("path".to_string(), serde_json::json!("notes.txt"));
    let read_ctx = ToolInspectionContext {
        tool_call_id: "c_read".to_string(),
        tool_name: "read".to_string(),
        args: read_args,
        is_read_only: Some(true),
        cwd: dir.path().to_path_buf(),
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&read_ctx).await,
        InspectionVerdict::Deny { .. }
    ));

    // Corrupt JSON fails closed.
    std::fs::write(&global_path, "{corrupt").unwrap();
    assert!(PermissionStore::load_from_paths(&global_path, None).is_err());
}

#[tokio::test]
async fn test_permission_store_arg_prefix_dispatch_and_path_glob_scope() {
    let dir = TestDir::new("perm_arg_dispatch");
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src").join("lib.rs"), "").unwrap();

    let store = PermissionStore::new(
        vec![
            PermissionRule {
                tool_name: "web_search".to_string(),
                arg_prefix: Some("rust ".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            },
            PermissionRule {
                tool_name: "*".to_string(),
                arg_prefix: None,
                path_glob: Some("src/**/*.rs".to_string()),
                action: PermissionAction::AlwaysAllow,
            },
            PermissionRule {
                tool_name: "mcp__custom__tool".to_string(),
                arg_prefix: Some("secret:".to_string()),
                path_glob: None,
                action: PermissionAction::NeverAllow,
            },
        ],
        None,
    );
    let mgr = ToolInspectionManager::new_with_store(
        PermissionMode::SmartApprove,
        dir.path().to_path_buf(),
        store,
    );

    let mut ws_args = serde_json::Map::new();
    ws_args.insert("query".to_string(), serde_json::json!("rust async"));
    let ws_ctx = ToolInspectionContext {
        tool_call_id: "ws_1".to_string(),
        tool_name: "web_search".to_string(),
        args: ws_args,
        is_read_only: Some(true),
        cwd: dir.path().to_path_buf(),
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&ws_ctx).await,
        InspectionVerdict::Deny { .. }
    ));

    // Spoofed "path" on non-path-bearing bash must NOT auto-allow via path_glob.
    let mut bash_args = serde_json::Map::new();
    bash_args.insert("command".to_string(), serde_json::json!("cargo check"));
    bash_args.insert("path".to_string(), serde_json::json!("src/lib.rs"));
    let bash_ctx = ToolInspectionContext {
        tool_call_id: "b_1".to_string(),
        tool_name: "bash".to_string(),
        args: bash_args,
        is_read_only: Some(false),
        cwd: dir.path().to_path_buf(),
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&bash_ctx).await,
        InspectionVerdict::RequireApproval { .. }
    ));

    // Generic MCP tool inspects all candidate string fields.
    let mut mcp_args = serde_json::Map::new();
    mcp_args.insert("command".to_string(), serde_json::json!("safe"));
    mcp_args.insert("target".to_string(), serde_json::json!("secret:token"));
    let mcp_ctx = ToolInspectionContext {
        tool_call_id: "m_1".to_string(),
        tool_name: "mcp__custom__tool".to_string(),
        args: mcp_args,
        is_read_only: Some(false),
        cwd: dir.path().to_path_buf(),
        origin: None,
    };
    assert!(matches!(
        mgr.inspect(&mcp_ctx).await,
        InspectionVerdict::Deny { .. }
    ));
}

fn inspect_ctx(
    tool_name: &str,
    args: serde_json::Map<String, serde_json::Value>,
    cwd: &std::path::Path,
) -> ToolInspectionContext {
    ToolInspectionContext {
        tool_call_id: format!("call_{tool_name}"),
        tool_name: tool_name.to_string(),
        args,
        is_read_only: Some(false),
        cwd: cwd.to_path_buf(),
        origin: None,
    }
}

#[tokio::test]
async fn security_and_permission_inspectors_fail_closed_across_all_apply_patch_paths() {
    use mehh_agent::{AgentTool, INSPECTED_TARGETS_ARG};
    use mehh_tools::{ApplyPatchTool, EditUndoStore};
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let dir = TestDir::new("inspect_apply_patch");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(ws.join("docs")).unwrap();
    std::fs::create_dir_all(ws.join("secrets")).unwrap();
    std::fs::write(dir.path().join("outside.txt"), "out\n").unwrap();
    std::fs::write(ws.join("src/a.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(ws.join("src/b.rs"), "pub fn b() {}\n").unwrap();
    std::fs::write(ws.join("docs/readme.md"), "hi\n").unwrap();
    std::fs::write(ws.join("secrets/key.txt"), "topsecret\n").unwrap();
    std::fs::write(ws.join(".env"), "KEY=val\n").unwrap();

    let src_allow_store = PermissionStore::new(
        vec![PermissionRule {
            tool_name: "apply_patch".to_string(),
            arg_prefix: None,
            path_glob: Some("src/**".to_string()),
            action: PermissionAction::AlwaysAllow,
        }],
        None,
    );

    // 1. Missing / malformed apply_patch fails closed (Deny) in both manager and store.
    let mgr_auto =
        ToolInspectionManager::new_with_store(PermissionMode::Auto, ws.clone(), PermissionStore::default());
    let empty_ctx = inspect_ctx("apply_patch", serde_json::Map::new(), &ws);
    assert!(matches!(mgr_auto.inspect(&empty_ctx).await, InspectionVerdict::Deny { .. }));
    assert!(matches!(
        src_allow_store.evaluate(&empty_ctx),
        Some(InspectionVerdict::Deny { .. })
    ));

    let bad_patch_args = serde_json::json!({ "patch": "not a valid patch" })
        .as_object()
        .unwrap()
        .clone();
    let bad_ctx = inspect_ctx("apply_patch", bad_patch_args, &ws);
    assert!(matches!(mgr_auto.inspect(&bad_ctx).await, InspectionVerdict::Deny { .. }));
    assert!(matches!(
        src_allow_store.evaluate(&bad_ctx),
        Some(InspectionVerdict::Deny { .. })
    ));

    // 2. Out-of-cwd Hunk #1 + protected .env Hunk #2 must Deny (never stop at RequireApproval).
    let out_and_env = concat!(
        "*** Begin Patch\n",
        "*** Update File: ../outside.txt\n",
        "@@\n",
        "-out\n",
        "+hacked\n",
        "*** Update File: .env\n",
        "@@\n",
        "-KEY=val\n",
        "+KEY=pwn\n",
        "*** End Patch\n",
    );
    let ctx_env = inspect_ctx(
        "apply_patch",
        serde_json::json!({ "patch": out_and_env }).as_object().unwrap().clone(),
        &ws,
    );
    assert!(
        matches!(mgr_auto.inspect(&ctx_env).await, InspectionVerdict::Deny { .. }),
        "protected path in Hunk #2 must override Hunk #1 out-of-cwd RequireApproval with Deny"
    );

    // 3. Benign + out-of-cwd in Auto -> RequireApproval with multi-file preview.
    let benign_and_out = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "@@\n",
        "-pub fn a() {}\n",
        "+pub fn a() { /* 1 */ }\n",
        "*** Update File: ../outside.txt\n",
        "@@\n",
        "-out\n",
        "+changed\n",
        "*** End Patch\n",
    );
    let ctx_out = inspect_ctx(
        "apply_patch",
        serde_json::json!({ "patch": benign_and_out }).as_object().unwrap().clone(),
        &ws,
    );
    match mgr_auto.inspect(&ctx_out).await {
        InspectionVerdict::RequireApproval { reason, preview } => {
            assert!(reason.contains("outside.txt"));
            let prev = preview.expect("multi-file preview expected");
            assert!(prev.contains("src/a.rs") && prev.contains("../outside.txt"), "preview: {prev}");
        }
        other => panic!("expected RequireApproval, got {other:?}"),
    }

    // 4. Partial AlwaysAllow (src/** matches src/a.rs, not docs/readme.md) -> store=None, SmartApprove=RequireApproval.
    let partial_patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "@@\n",
        "-pub fn a() {}\n",
        "+pub fn a() { /* 2 */ }\n",
        "*** Update File: docs/readme.md\n",
        "@@\n",
        "-hi\n",
        "+hello\n",
        "*** End Patch\n",
    );
    let ctx_partial = inspect_ctx(
        "apply_patch",
        serde_json::json!({ "patch": partial_patch }).as_object().unwrap().clone(),
        &ws,
    );
    assert_eq!(src_allow_store.evaluate(&ctx_partial), None);
    let mgr_smart = ToolInspectionManager::new_with_store(
        PermissionMode::SmartApprove,
        ws.clone(),
        src_allow_store.clone(),
    );
    match mgr_smart.inspect(&ctx_partial).await {
        InspectionVerdict::RequireApproval { preview, .. } => {
            let prev = preview.expect("multi-file preview expected");
            assert!(prev.contains("src/a.rs") && prev.contains("docs/readme.md"), "preview: {prev}");
        }
        other => panic!("expected RequireApproval for partially covered patch, got {other:?}"),
    }

    // 5. All-covered AlwaysAllow (src/**) -> Some(Allow), approved_paths carries exact raw hunk keys,
    //    and ApplyPatchTool executes cleanly when passed serialized INSPECTED_TARGETS_ARG.
    let covered_patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "@@\n",
        "-pub fn a() {}\n",
        "+pub fn a() { /* ok */ }\n",
        "*** Update File: src/b.rs\n",
        "*** Move to: src/c.rs\n",
        "@@\n",
        "-pub fn b() {}\n",
        "+pub fn c() {}\n",
        "*** End Patch\n",
    );
    let covered_args = serde_json::json!({ "input": covered_patch })
        .as_object()
        .unwrap()
        .clone();
    let ctx_covered = inspect_ctx("apply_patch", covered_args.clone(), &ws);
    assert_eq!(src_allow_store.evaluate(&ctx_covered), Some(InspectionVerdict::Allow));

    let auth = mgr_smart.inspect_and_authorize(&ctx_covered, None).await;
    assert!(!auth.block, "all-covered AlwaysAllow patch must be permitted");
    assert!(auth.approved_path.is_none());
    let approved_map = auth.approved_paths.expect("approved_paths must be populated");
    assert_eq!(approved_map.len(), 3);
    assert!(approved_map.contains_key("src/a.rs"));
    assert!(approved_map.contains_key("src/b.rs"));
    assert!(approved_map.contains_key("src/c.rs"));

    let mut exec_args = covered_args;
    let serialized_targets: serde_json::Map<String, serde_json::Value> = approved_map
        .into_iter()
        .map(|(k, v)| (k, serde_json::Value::String(v.to_string_lossy().into_owned())))
        .collect();
    exec_args.insert(
        INSPECTED_TARGETS_ARG.to_string(),
        serde_json::Value::Object(serialized_targets),
    );
    let undo_store = Arc::new(EditUndoStore::new());
    ApplyPatchTool::new(ws.clone())
        .with_undo_store(undo_store)
        .execute("exec_patch", exec_args, CancellationToken::new(), None)
        .await
        .expect("ApplyPatchTool must accept inspector-bound approved_paths");
    assert_eq!(
        std::fs::read_to_string(ws.join("src/a.rs")).unwrap(),
        "pub fn a() { /* ok */ }\n"
    );
    assert!(!ws.join("src/b.rs").exists());
    assert_eq!(
        std::fs::read_to_string(ws.join("src/c.rs")).unwrap(),
        "pub fn c() {}\n"
    );

    // 6. Workspace NeverAllow on secrets/** blocks multi-file Update/Move even with global Allow.
    let user_file = dir.path().join("user_perm.json");
    let ws_file = dir.path().join("ws_perm.json");
    std::fs::write(&user_file, r#"{"rules":[{"tool_name":"*","action":"always_allow"}]}"#).unwrap();
    std::fs::write(
        &ws_file,
        r#"{"rules":[{"tool_name":"apply_patch","path_glob":"secrets/**","action":"never_allow"}]}"#,
    )
    .unwrap();
    let ws_deny_store = PermissionStore::load_from_paths(&user_file, Some(&ws_file)).unwrap();
    let mgr_ws_deny = ToolInspectionManager::new_with_store(PermissionMode::Auto, ws.clone(), ws_deny_store);

    let touch_secret = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "@@\n",
        "-pub fn a() { /* ok */ }\n",
        "+pub fn a() {}\n",
        "*** Update File: secrets/key.txt\n",
        "@@\n",
        "-topsecret\n",
        "+leaked\n",
        "*** End Patch\n",
    );
    let move_secret = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "*** Move to: secrets/moved.txt\n",
        "*** End Patch\n",
    );
    for p in [touch_secret, move_secret] {
        let ctx_ws = inspect_ctx(
            "apply_patch",
            serde_json::json!({ "patch": p }).as_object().unwrap().clone(),
            &ws,
        );
        assert!(
            matches!(mgr_ws_deny.inspect(&ctx_ws).await, InspectionVerdict::Deny { .. }),
            "workspace NeverAllow on secrets/** must deny multi-file patch: {p}"
        );
    }
}

#[tokio::test]
async fn undo_edit_last_tx_respects_never_allow_out_of_cwd_and_survives_reload_policy() {
    use mehh_agent::{AgentTool, INSPECTED_TARGETS_ARG};
    use mehh_coding_agent::tool_inspection::UndoStoreSlot;
    use mehh_tools::{ApplyPatchTool, EditUndoStore, UndoEditTool, WriteTool};
    use std::sync::{Arc, RwLock};
    use tokio_util::sync::CancellationToken;

    let dir = TestDir::new("inspect_undo_last_tx");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(ws.join("secrets")).unwrap();
    std::fs::write(ws.join("src/a.rs"), "v1\n").unwrap();
    std::fs::write(ws.join("secrets/b.rs"), "sec1\n").unwrap();

    // 1. Unattached undo_store denies omitted-path undo_edit; conflicting/empty args also Deny.
    let mgr = ToolInspectionManager::new_with_store(
        PermissionMode::Auto,
        ws.clone(),
        PermissionStore::default(),
    );
    for bad_args in [
        serde_json::json!({}),
        serde_json::json!({ "scope": "last_tx" }),
        serde_json::json!({ "path": "src/a.rs", "scope": "last_tx" }),
        serde_json::json!({ "scope": "file" }),
        serde_json::json!({ "path": "   " }),
    ] {
        let ctx = inspect_ctx("undo_edit", bad_args.as_object().unwrap().clone(), &ws);
        assert!(
            matches!(mgr.inspect(&ctx).await, InspectionVerdict::Deny { .. }),
            "expected Deny for {ctx:?}"
        );
    }

    // 2. Attach empty EditUndoStore: path_glob AlwaysAllow returns None in store,
    //    Auto mode binds empty approved_paths, and late-pushed tx fails closed in UndoEditTool.
    let store = Arc::new(EditUndoStore::new());
    mgr.set_undo_store(store.clone());

    let slot: UndoStoreSlot = Arc::new(RwLock::new(Some(store.clone())));
    let src_allow_store = PermissionStore::new(
        vec![PermissionRule {
            tool_name: "undo_edit".to_string(),
            arg_prefix: None,
            path_glob: Some("src/**".to_string()),
            action: PermissionAction::AlwaysAllow,
        }],
        None,
    );
    let empty_undo_ctx = inspect_ctx(
        "undo_edit",
        serde_json::json!({ "scope": "last_tx" }).as_object().unwrap().clone(),
        &ws,
    );
    assert_eq!(src_allow_store.evaluate_with_undo_store(&empty_undo_ctx, Some(&slot)), None);

    let auth_empty = mgr.inspect_and_authorize(&empty_undo_ctx, None).await;
    assert!(!auth_empty.block);
    assert!(auth_empty.approved_path.is_none());
    let empty_map = auth_empty.approved_paths.expect("empty approved_paths map must be Some({})");
    assert!(empty_map.is_empty());

    // Record a real WriteTool edit AFTER inspection -> bound empty map rejects late tx!
    WriteTool::new(ws.clone())
        .with_undo_store(store.clone())
        .execute(
            "w1",
            serde_json::json!({ "path": "src/late.txt", "content": "late\n" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    let mut late_undo_args = serde_json::json!({ "scope": "last_tx" }).as_object().unwrap().clone();
    late_undo_args.insert(
        INSPECTED_TARGETS_ARG.to_string(),
        serde_json::Value::Object(
            empty_map
                .into_iter()
                .map(|(k, v)| (k, serde_json::Value::String(v.to_string_lossy().into_owned())))
                .collect(),
        ),
    );
    assert!(
        UndoEditTool::new(ws.clone(), store.clone())
            .execute("u_late", late_undo_args, CancellationToken::new(), None)
            .await
            .is_err(),
        "empty inspected target map must fail closed if a tx is pushed later"
    );

    // 3. Multi-file ApplyPatchTool edit (src/a.rs + secrets/b.rs) respects NeverAllow secrets/**
    //    AND survives ToolInspectionManager::reload_policy.
    let multi_patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "@@\n",
        "-v1\n",
        "+v2\n",
        "*** Update File: secrets/b.rs\n",
        "@@\n",
        "-sec1\n",
        "+sec2\n",
        "*** End Patch\n",
    );
    ApplyPatchTool::new(ws.clone())
        .with_undo_store(store.clone())
        .execute(
            "p_sec",
            serde_json::json!({ "patch": multi_patch }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    let never_secrets_store = PermissionStore::new(
        vec![PermissionRule {
            tool_name: "undo_edit".to_string(),
            arg_prefix: None,
            path_glob: Some("secrets/**".to_string()),
            action: PermissionAction::NeverAllow,
        }],
        None,
    );
    let mgr_sec = ToolInspectionManager::new_with_store(
        PermissionMode::Auto,
        ws.clone(),
        never_secrets_store.clone(),
    );
    mgr_sec.set_undo_store(store.clone());
    assert!(matches!(
        mgr_sec.inspect(&empty_undo_ctx).await,
        InspectionVerdict::Deny { .. }
    ));

    // Reload policy and verify undo_store slot stays attached and still denies secrets/**!
    mgr_sec.reload_policy(PermissionMode::Auto, never_secrets_store);
    assert!(
        matches!(mgr_sec.inspect(&empty_undo_ctx).await, InspectionVerdict::Deny { .. }),
        "UndoStoreSlot must remain attached after reload_policy"
    );

    // 4. Out-of-cwd WriteTool edit recorded -> Auto mode requires approval for last_tx undo.
    WriteTool::new(ws.clone())
        .with_undo_store(store.clone())
        .execute(
            "w_out",
            serde_json::json!({ "path": "../outside.txt", "content": "ext\n" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    match mgr.inspect(&empty_undo_ctx).await {
        InspectionVerdict::RequireApproval { reason, preview } => {
            assert!(reason.contains("outside.txt"), "reason: {reason}");
            let prev = preview.expect("preview expected");
            assert!(prev.contains("outside.txt"), "preview: {prev}");
        }
        other => panic!("expected RequireApproval for out-of-cwd last_tx undo, got {other:?}"),
    }

    // 5. Real in-cwd ApplyPatchTool edit -> Auto mode authorizes and binds approved_paths,
    //    and UndoEditTool with bound INSPECTED_TARGETS_ARG restores both files.
    let in_cwd_patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/a.rs\n",
        "@@\n",
        "-v2\n",
        "+v3\n",
        "*** Add File: src/added.rs\n",
        "+new\n",
        "*** End Patch\n",
    );
    ApplyPatchTool::new(ws.clone())
        .with_undo_store(store.clone())
        .execute(
            "p_in",
            serde_json::json!({ "patch": in_cwd_patch }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    let auth_undo = mgr.inspect_and_authorize(&empty_undo_ctx, None).await;
    assert!(!auth_undo.block);
    let undo_targets = auth_undo.approved_paths.expect("approved_paths expected");
    assert_eq!(undo_targets.len(), 2);

    let mut exec_undo_args = serde_json::json!({ "scope": "last_tx" }).as_object().unwrap().clone();
    exec_undo_args.insert(
        INSPECTED_TARGETS_ARG.to_string(),
        serde_json::Value::Object(
            undo_targets
                .into_iter()
                .map(|(k, v)| (k, serde_json::Value::String(v.to_string_lossy().into_owned())))
                .collect(),
        ),
    );
    UndoEditTool::new(ws.clone(), store)
        .execute("u_real", exec_undo_args, CancellationToken::new(), None)
        .await
        .expect("bound UndoEditTool last_tx must succeed");
    assert_eq!(std::fs::read_to_string(ws.join("src/a.rs")).unwrap(), "v2\n");
    assert!(!ws.join("src/added.rs").exists());
}

#[tokio::test]
async fn undo_edit_and_apply_patch_chat_approve_lock_refresh_move_and_preview_edge_cases() {
    use async_trait::async_trait;
    use mehh_agent::{AgentTool, INSPECTED_TARGETS_ARG};
    use mehh_coding_agent::tool_inspection::ApprovalHandler;
    use mehh_tools::file_mutation_queue::get_mutation_queue_key;
    use mehh_tools::{ApplyPatchTool, EditUndoStore, UndoEditTool, UndoOp, WriteTool};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    let dir = TestDir::new("inspect_patch_undo_edges");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(ws.join("secrets")).unwrap();
    std::fs::write(ws.join("src/a.rs"), "a\n").unwrap();
    std::fs::write(ws.join("src/b.rs"), "b\n").unwrap();
    std::fs::write(ws.join("secrets/hidden.txt"), "secret\n").unwrap();

    let bind_targets = |map: std::collections::HashMap<String, PathBuf>| {
        serde_json::Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, serde_json::Value::String(v.to_string_lossy().into_owned())))
                .collect(),
        )
    };

    // 1. PermissionMode::Chat blocks apply_patch & undo_edit(last_tx) even with AlwaysAllow("*").
    let store = Arc::new(EditUndoStore::new());
    WriteTool::new(ws.clone())
        .with_undo_store(store.clone())
        .execute(
            "w_init",
            serde_json::json!({ "path": "src/a.rs", "content": "a1\n" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();

    let wildcard_allow = PermissionStore::new(
        vec![PermissionRule {
            tool_name: "*".to_string(),
            arg_prefix: None,
            path_glob: None,
            action: PermissionAction::AlwaysAllow,
        }],
        None,
    );
    let mgr_chat =
        ToolInspectionManager::new_with_store(PermissionMode::Chat, ws.clone(), wildcard_allow);
    mgr_chat.set_undo_store(store.clone());

    let sample_patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-a1\n+a2\n*** End Patch\n";
    let patch_ctx = inspect_ctx(
        "apply_patch",
        serde_json::json!({ "patch": sample_patch }).as_object().unwrap().clone(),
        &ws,
    );
    let undo_last_ctx = inspect_ctx(
        "undo_edit",
        serde_json::json!({ "scope": "last_tx" }).as_object().unwrap().clone(),
        &ws,
    );
    assert!(matches!(mgr_chat.inspect(&patch_ctx).await, InspectionVerdict::Deny { .. }));
    assert!(matches!(mgr_chat.inspect(&undo_last_ctx).await, InspectionVerdict::Deny { .. }));

    // 2. PermissionMode::Approve surfaces multi-file preview for both tools and truncates >12 lines.
    let mgr_approve = ToolInspectionManager::new_with_store(
        PermissionMode::Approve,
        ws.clone(),
        PermissionStore::default(),
    );
    mgr_approve.set_undo_store(store.clone());
    match mgr_approve.inspect(&patch_ctx).await {
        InspectionVerdict::RequireApproval { preview, .. } => {
            let p = preview.expect("approve mode preview for apply_patch");
            assert!(p.contains("src/a.rs"), "got: {p}");
        }
        other => panic!("expected RequireApproval, got {other:?}"),
    }
    match mgr_approve.inspect(&undo_last_ctx).await {
        InspectionVerdict::RequireApproval { preview, .. } => {
            let p = preview.expect("approve mode preview for undo_edit");
            assert!(p.contains("undo tx #") && p.contains("src/a.rs"), "got: {p}");
        }
        other => panic!("expected RequireApproval, got {other:?}"),
    }

    let mut fourteen_patch = String::from("*** Begin Patch\n");
    for idx in 1..=14 {
        fourteen_patch.push_str(&format!("*** Add File: src/f{idx:02}.txt\n+hi\n"));
    }
    fourteen_patch.push_str("*** End Patch\n");
    let fourteen_ctx = inspect_ctx(
        "apply_patch",
        serde_json::json!({ "patch": fourteen_patch }).as_object().unwrap().clone(),
        &ws,
    );
    match mgr_approve.inspect(&fourteen_ctx).await {
        InspectionVerdict::RequireApproval { preview, .. } => {
            let p = preview.expect("14-file preview expected");
            assert!(p.contains("... (+2 more)"), "expected truncation line, got: {p}");
        }
        other => panic!("expected RequireApproval, got {other:?}"),
    }

    // 3. arg_prefix path rule on apply_patch blocks matching paths.
    let prefix_deny = PermissionStore::new(
        vec![PermissionRule {
            tool_name: "apply_patch".to_string(),
            arg_prefix: Some("src".to_string()),
            path_glob: None,
            action: PermissionAction::NeverAllow,
        }],
        None,
    );
    assert!(matches!(prefix_deny.evaluate(&patch_ctx), Some(InspectionVerdict::Deny { .. })));

    // 4. RevertMove (cross-path and case-only) bound end-to-end through inspect_and_authorize -> UndoEditTool.
    let mgr_auto = ToolInspectionManager::new_with_store(
        PermissionMode::Auto,
        ws.clone(),
        PermissionStore::default(),
    );
    let move_store = Arc::new(EditUndoStore::new());
    mgr_auto.set_undo_store(move_store.clone());

    std::fs::write(ws.join("src/m1.rs"), "m1\n").unwrap();
    let move_patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/m1.rs\n",
        "*** Move to: src/m2.rs\n",
        "@@\n",
        "-m1\n",
        "+m2\n",
        "*** End Patch\n",
    );
    ApplyPatchTool::new(ws.clone())
        .with_undo_store(move_store.clone())
        .execute(
            "p_move",
            serde_json::json!({ "patch": move_patch }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    let auth_move = mgr_auto.inspect_and_authorize(&undo_last_ctx, None).await;
    assert!(!auth_move.block);
    let mut u_move_args = serde_json::json!({ "scope": "last_tx" }).as_object().unwrap().clone();
    u_move_args.insert(
        INSPECTED_TARGETS_ARG.to_string(),
        bind_targets(auth_move.approved_paths.unwrap()),
    );
    UndoEditTool::new(ws.clone(), move_store.clone())
        .execute("u_move", u_move_args, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(ws.join("src/m1.rs")).unwrap(), "m1\n");
    assert!(!ws.join("src/m2.rs").exists());

    std::fs::write(ws.join("src/foo.rs"), "old\n").unwrap();
    let case_patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: src/foo.rs\n",
        "*** Move to: src/Foo.rs\n",
        "@@\n",
        "-old\n",
        "+new\n",
        "*** End Patch\n",
    );
    ApplyPatchTool::new(ws.clone())
        .with_undo_store(move_store.clone())
        .execute(
            "p_case",
            serde_json::json!({ "patch": case_patch }).as_object().unwrap().clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    let auth_case = mgr_auto.inspect_and_authorize(&undo_last_ctx, None).await;
    assert!(!auth_case.block);
    let mut u_case_args = serde_json::json!({ "scope": "last_tx" }).as_object().unwrap().clone();
    u_case_args.insert(
        INSPECTED_TARGETS_ARG.to_string(),
        bind_targets(auth_case.approved_paths.unwrap()),
    );
    UndoEditTool::new(ws.clone(), move_store.clone())
        .execute("u_case", u_case_args, CancellationToken::new(), None)
        .await
        .unwrap();
    let src_entries: Vec<String> = std::fs::read_dir(ws.join("src"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(src_entries.iter().any(|n| n == "foo.rs"));
    assert!(!src_entries.iter().any(|n| n == "Foo.rs"));

    // 5. RepetitionInspector allows 4 consecutive distinct-tx undos, then breaks on 4th repeated empty-tx call.
    let rep_store = Arc::new(EditUndoStore::new());
    let mgr_rep = ToolInspectionManager::new_with_store(
        PermissionMode::Auto,
        ws.clone(),
        PermissionStore::default(),
    );
    mgr_rep.set_undo_store(rep_store.clone());

    for i in 0..4 {
        let fname = format!("src/rep_{i}.txt");
        WriteTool::new(ws.clone())
            .with_undo_store(rep_store.clone())
            .execute(
                &format!("wr_{i}"),
                serde_json::json!({ "path": fname, "content": format!("v{i}\n") })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let auth = mgr_rep.inspect_and_authorize(&undo_last_ctx, None).await;
        assert!(
            !auth.block,
            "undo #{i} on distinct transaction must NOT trip repetition breaker: {:?}",
            auth.reason
        );
        let mut u_args = serde_json::json!({ "scope": "last_tx" }).as_object().unwrap().clone();
        u_args.insert(
            INSPECTED_TARGETS_ARG.to_string(),
            bind_targets(auth.approved_paths.unwrap()),
        );
        UndoEditTool::new(ws.clone(), rep_store.clone())
            .execute(&format!("ur_{i}"), u_args, CancellationToken::new(), None)
            .await
            .unwrap();
    }
    assert!(!rep_store.has_transaction());
    for attempt in 0..3 {
        assert!(
            matches!(mgr_rep.inspect(&undo_last_ctx).await, InspectionVerdict::Allow),
            "empty-store attempt {attempt} <= 3 allowed in Auto"
        );
    }
    assert!(
        matches!(mgr_rep.inspect(&undo_last_ctx).await, InspectionVerdict::Deny { .. }),
        "4th repeated empty-store undo_edit must trip repetition breaker"
    );

    // 6. Differing recorded_target appears in approval preview when it triggers AskBefore.
    let diff_store = Arc::new(EditUndoStore::new());
    diff_store.push_transaction(
        "retargeted".to_string(),
        vec![UndoOp::RestoreExisted {
            queue_key: get_mutation_queue_key(&ws.join("src/a.rs")),
            path: ws.join("src/a.rs"),
            target: ws.join("secrets/hidden.txt"),
            pre_bytes: Arc::from(b"orig".as_slice()),
            expected_post_hash: None,
            permissions: None,
        }],
    );
    let diff_slot: mehh_coding_agent::tool_inspection::UndoStoreSlot =
        Arc::new(std::sync::RwLock::new(Some(diff_store)));
    let ask_secret = PermissionStore::new(
        vec![PermissionRule {
            tool_name: "undo_edit".to_string(),
            arg_prefix: None,
            path_glob: Some("secrets/**".to_string()),
            action: PermissionAction::AskBefore,
        }],
        None,
    );
    match ask_secret.evaluate_with_undo_store(&undo_last_ctx, Some(&diff_slot)) {
        Some(InspectionVerdict::RequireApproval { preview, .. }) => {
            let p = preview.expect("preview expected");
            assert!(
                p.contains("secrets/hidden.txt"),
                "differing recorded_target must appear in approval preview, got: {p}"
            );
        }
        other => panic!("expected RequireApproval, got {other:?}"),
    }

    // 7a. Under approval_lock: pushing a .env tx while Call 1 holds the lock denies queued Call 2 without prompting.
    struct BlockingApproveHandler {
        mgr: Arc<ToolInspectionManager>,
        grant_session_allow: bool,
        calls: AtomicUsize,
        entered: Notify,
        release: Notify,
    }
    #[async_trait]
    impl ApprovalHandler for BlockingApproveHandler {
        async fn request_approval(
            &self,
            _ctx: &ToolInspectionContext,
            _reason: &str,
            _preview: Option<&str>,
        ) -> bool {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.release.notified().await;
            if self.grant_session_allow {
                self.mgr
                    .try_add_session_permission_rule(PermissionRule {
                        tool_name: "undo_edit".to_string(),
                        arg_prefix: None,
                        path_glob: None,
                        action: PermissionAction::AlwaysAllow,
                    })
                    .await
                    .unwrap();
            }
            true
        }
    }

    let lock_store_1 = Arc::new(EditUndoStore::new());
    WriteTool::new(ws.clone())
        .with_undo_store(lock_store_1.clone())
        .execute(
            "lw1",
            serde_json::json!({ "path": "src/a.rs", "content": "tx1\n" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    let mgr_lock1 = Arc::new(ToolInspectionManager::new_with_store(
        PermissionMode::Approve,
        ws.clone(),
        PermissionStore::default(),
    ));
    mgr_lock1.set_undo_store(lock_store_1.clone());
    let h1 = Arc::new(BlockingApproveHandler {
        mgr: mgr_lock1.clone(),
        grant_session_allow: false,
        calls: AtomicUsize::new(0),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let t1 = tokio::spawn({
        let mgr = mgr_lock1.clone();
        let h = h1.clone();
        let ctx = undo_last_ctx.clone();
        async move {
            mgr.inspect_and_authorize_cancellable(&ctx, Some(h.as_ref()), &CancellationToken::new())
                .await
        }
    });
    h1.entered.notified().await;
    let t2 = tokio::spawn({
        let mgr = mgr_lock1.clone();
        let h = h1.clone();
        let ctx = undo_last_ctx.clone();
        async move {
            mgr.inspect_and_authorize_cancellable(&ctx, Some(h.as_ref()), &CancellationToken::new())
                .await
        }
    });
    tokio::task::yield_now().await;

    // Mutate undo_store to touch .env before releasing Call 1.
    WriteTool::new(ws.clone())
        .with_undo_store(lock_store_1)
        .execute(
            "lw_env",
            serde_json::json!({ "path": ".env", "content": "SECRET=1\n" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    h1.release.notify_one();
    let (r1, r2) = tokio::join!(t1, t2);
    assert!(
        r1.unwrap().block,
        "Call 1 must fail closed when a newer undo transaction was pushed during approval"
    );
    let res2 = r2.unwrap();
    assert!(
        res2.block,
        "queued Call 2 must re-extract tx #2 (.env) under approval_lock and deny"
    );
    assert_eq!(h1.calls.load(Ordering::SeqCst), 1);

    // 7b. Under approval_lock: benign tx #2 + session AlwaysAllow refreshes approved_paths cleanly.
    let lock_store_2 = Arc::new(EditUndoStore::new());
    WriteTool::new(ws.clone())
        .with_undo_store(lock_store_2.clone())
        .execute(
            "lw_x",
            serde_json::json!({ "path": "src/a.rs", "content": "x1\n" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    let mgr_lock2 = Arc::new(ToolInspectionManager::new_with_store(
        PermissionMode::Approve,
        ws.clone(),
        PermissionStore::default(),
    ));
    mgr_lock2.set_undo_store(lock_store_2.clone());
    let h2 = Arc::new(BlockingApproveHandler {
        mgr: mgr_lock2.clone(),
        grant_session_allow: true,
        calls: AtomicUsize::new(0),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let t_a = tokio::spawn({
        let mgr = mgr_lock2.clone();
        let h = h2.clone();
        let ctx = undo_last_ctx.clone();
        async move {
            mgr.inspect_and_authorize_cancellable(&ctx, Some(h.as_ref()), &CancellationToken::new())
                .await
        }
    });
    h2.entered.notified().await;
    let t_b = tokio::spawn({
        let mgr = mgr_lock2.clone();
        let h = h2.clone();
        let ctx = undo_last_ctx.clone();
        async move {
            mgr.inspect_and_authorize_cancellable(&ctx, Some(h.as_ref()), &CancellationToken::new())
                .await
        }
    });
    tokio::task::yield_now().await;

    WriteTool::new(ws.clone())
        .with_undo_store(lock_store_2.clone())
        .execute(
            "lw_y",
            serde_json::json!({ "path": "src/b.rs", "content": "y2\n" })
                .as_object()
                .unwrap()
                .clone(),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
    h2.release.notify_one();
    let (ra, rb) = tokio::join!(t_a, t_b);
    assert!(
        ra.unwrap().block,
        "Call 1 must fail closed when a newer undo transaction was pushed during approval"
    );
    let rb = rb.unwrap();
    assert!(!rb.block);
    assert_eq!(h2.calls.load(Ordering::SeqCst), 1);

    let key_y = get_mutation_queue_key(&ws.join("src/b.rs"));
    let fresh_map = rb.approved_paths.expect("refreshed approved_paths expected");
    assert!(
        fresh_map.contains_key(&key_y),
        "queued call must bind refreshed tx #2 key ({key_y}), got {fresh_map:?}"
    );
    let mut u_fresh_args = serde_json::json!({ "scope": "last_tx" }).as_object().unwrap().clone();
    u_fresh_args.insert(INSPECTED_TARGETS_ARG.to_string(), bind_targets(fresh_map));
    UndoEditTool::new(ws.clone(), lock_store_2)
        .execute("u_fresh", u_fresh_args, CancellationToken::new(), None)
        .await
        .expect("UndoEditTool must accept refreshed approved_paths for tx #2");
    assert_eq!(std::fs::read_to_string(ws.join("src/b.rs")).unwrap(), "b\n");
}


