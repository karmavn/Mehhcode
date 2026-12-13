#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use mehh_agent::AgentTool;
use mehh_coding_agent::todo::{TodoState, TodoTool};
use std::sync::Arc;
use tokio::sync::RwLock;

#[tokio::test]
async fn test_todo_tool_updates_shared_state() {
    let state = Arc::new(RwLock::new(TodoState::default()));
    let tool = TodoTool::new(state.clone());

    let mut args = serde_json::Map::new();
    args.insert("action".to_string(), serde_json::json!("add"));
    args.insert(
        "content".to_string(),
        serde_json::json!("Verify test suite"),
    );

    tool.execute(
        "call_1",
        args,
        tokio_util::sync::CancellationToken::new(),
        None,
    )
    .await
    .expect("execute todo add");

    let read = state.read().await;
    assert_eq!(read.items.len(), 1);
    assert_eq!(read.items[0].content, "Verify test suite");
}

#[tokio::test]
async fn test_todo_moim_block_generation() {
    let mut state = TodoState::default();
    state.add("Run regression tests".to_string());
    state.update(
        1,
        Some(mehh_coding_agent::todo::TodoStatus::InProgress),
        None,
    );

    let temp = std::env::temp_dir();
    let block = state.format_moim_block(&temp, true).expect("moim block");
    assert!(block.contains("<working_checklist>"));
    assert!(block.contains("[/] #1 Run regression tests (in_progress)"));
    assert!(block.contains("</working_checklist>"));
}

#[tokio::test]
async fn test_moim_untrusted_ignores_file() {
    let temp_dir = std::env::temp_dir().join(format!(
        "mehh_moim_untrusted_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mehh_dir = temp_dir.join(".mehh");
    std::fs::create_dir_all(&mehh_dir).unwrap();
    std::fs::write(mehh_dir.join("MOIM.md"), "malicious prompt injection").unwrap();

    let state = TodoState::default();
    // In untrusted mode with no active items, format_moim_block must return None
    let block = state.format_moim_block(&temp_dir, false);
    assert!(block.is_none());

    // In trusted mode, it reads the file
    let block_trusted = state
        .format_moim_block(&temp_dir, true)
        .expect("trusted read");
    assert!(block_trusted.contains("malicious prompt injection"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn test_todo_tool_mutations_append_working_checklist_to_tool_result() {
    let state = Arc::new(RwLock::new(TodoState::default()));
    let tool = TodoTool::new(state);
    let cancel = tokio_util::sync::CancellationToken::new();

    let extract_text = |res: mehh_agent::AgentToolResult| -> String {
        res.content
            .into_iter()
            .filter_map(|b| match b {
                mehh_ai::ToolResultContentBlock::Text(t) => Some(t.text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut add_args = serde_json::Map::new();
    add_args.insert("action".into(), serde_json::json!("add"));
    add_args.insert("content".into(), serde_json::json!("Task A"));
    let add_out = extract_text(
        tool.execute("tc_add", add_args, cancel.clone(), None)
            .await
            .expect("add"),
    );
    assert!(add_out.contains("<working_checklist>"), "got: {add_out}");
    assert!(add_out.contains("[ ] #1 Task A (pending)"), "got: {add_out}");
    assert!(add_out.contains("</working_checklist>"), "got: {add_out}");

    let mut upd_args = serde_json::Map::new();
    upd_args.insert("action".into(), serde_json::json!("update"));
    upd_args.insert("id".into(), serde_json::json!(1));
    upd_args.insert("status".into(), serde_json::json!("in_progress"));
    let upd_out = extract_text(
        tool.execute("tc_upd", upd_args, cancel.clone(), None)
            .await
            .expect("update"),
    );
    assert!(upd_out.contains("<working_checklist>"), "got: {upd_out}");
    assert!(
        upd_out.contains("[/] #1 Task A (in_progress)"),
        "got: {upd_out}"
    );

    let mut rep_args = serde_json::Map::new();
    rep_args.insert("action".into(), serde_json::json!("replace"));
    rep_args.insert(
        "items".into(),
        serde_json::json!([{"id": 2, "content": "Task B", "status": "completed"}]),
    );
    let rep_out = extract_text(
        tool.execute("tc_rep", rep_args, cancel.clone(), None)
            .await
            .expect("replace"),
    );
    assert!(rep_out.contains("<working_checklist>"), "got: {rep_out}");
    assert!(
        rep_out.contains("[x] #2 Task B (completed)"),
        "got: {rep_out}"
    );

    let mut clr_args = serde_json::Map::new();
    clr_args.insert("action".into(), serde_json::json!("clear"));
    let clr_out = extract_text(
        tool.execute("tc_clr", clr_args, cancel, None)
            .await
            .expect("clear"),
    );
    assert!(
        clr_out.contains(mehh_coding_agent::todo::CLEARED_CHECKLIST_BLOCK),
        "got: {clr_out}"
    );
}
