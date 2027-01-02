use std::fs::{create_dir_all, OpenOptions};
use std::io::Write;
use std::path::Path;

use super::*;
use mehh_ai::{now_ms, UserContent, UserMessage};
use std::sync::mpsc;
use std::time::Duration;

fn run_with_timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(1))
        .expect("operation hung on a parentId cycle")
}

fn cyclic_session() -> SessionManager {
    let mut s = SessionManager::in_memory(std::env::temp_dir());
    let mk = |id: &str, parent: Option<&str>| SessionEntry {
        id: id.to_string(),
        parent_id: parent.map(str::to_string),
        timestamp: "2026-01-01T00:00:00.000Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text(id.to_string()),
                timestamp: now_ms(),
            }),
        },
    };
    // A.parentId = B and B.parentId = A; the active leaf is A.
    s.entries = vec![mk("A", Some("B")), mk("B", Some("A"))];
    s.by_id.insert("A".to_string(), 0);
    s.by_id.insert("B".to_string(), 1);
    s.leaf_id = Some("A".to_string());
    s
}

#[test]
fn test_new_session_and_active_path_entries() {
    let temp = crate::TempTestDir::new("mehh_session_test");
    let temp_dir = temp.path();
    let session_file = temp_dir.join("test_session.jsonl");

    let mut session = SessionManager::open_file(&session_file, temp_dir).unwrap();
    let initial_id = session.session_id().to_string();

    let m1 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Hello 1".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let m2 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Hello 2".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let active = session.active_path_entries();
    assert_eq!(active.len(), 2);
    assert_eq!(active[0].id, m1);
    assert_eq!(active[1].id, m2);

    // Start new session
    session.new_session().unwrap();
    assert_ne!(session.session_id(), initial_id);
    assert_eq!(session.entries().len(), 0);
    assert!(session.leaf_id().is_none());
    assert_eq!(session.active_path_entries().len(), 0);

}

#[test]
fn test_build_tree_and_fork_and_clone() {
    let temp = crate::TempTestDir::new("mehh_tree_test");
    let temp_dir = temp.path();
    let session_file = temp_dir.join("main_session.jsonl");

    let mut session = SessionManager::open_file(&session_file, temp_dir).unwrap();

    // Entry 1: User prompt
    let m1 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Build a web server".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    // Entry 2: Assistant reply
    let m2 = session
        .append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            "Here is code",
        )))
        .unwrap();

    // Entry 3: Branch A follow-up
    let m3 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Add database connection".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    // Branch from m2 into Branch B
    session.branch_from(&m2).unwrap();
    let m4 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Use in-memory storage instead".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    // Verify build_tree
    let tree = session.build_tree();
    assert_eq!(tree.len(), 4);
    assert_eq!(tree[0].entry_id, m1);
    assert_eq!(tree[0].depth, 0);
    assert!(tree[0].is_active);
    assert!(!tree[0].is_leaf);
    assert!(tree[0].is_user_or_branch);
    assert_eq!(tree[0].label, "User: Build a web server");

    assert_eq!(tree[1].entry_id, m2);
    assert_eq!(tree[1].depth, 1);
    assert!(tree[1].is_active);
    assert!(!tree[1].is_leaf);
    assert!(!tree[1].is_user_or_branch);

    // Children of m2: m3 and m4
    assert_eq!(tree[2].entry_id, m3);
    assert_eq!(tree[2].depth, 2);
    assert!(!tree[2].is_active); // m3 is inactive branch A
    assert!(!tree[2].is_leaf);

    assert_eq!(tree[3].entry_id, m4);
    assert_eq!(tree[3].depth, 2);
    assert!(tree[3].is_active); // m4 is active leaf branch B
    assert!(tree[3].is_leaf);

    // Test fork_at m3 (Branch A)
    let forked = session.fork_at(Some(&m3)).unwrap();
    assert_eq!(forked.entries().len(), 3); // m1, m2, m3
    assert_eq!(forked.leaf_id(), Some(m3.as_str()));
    assert_eq!(
        forked.header().parent_session.as_deref(),
        Some(session_file.display().to_string().as_str())
    );
    let forked_active = forked.active_path_entries();
    assert_eq!(forked_active.len(), 3);
    assert_eq!(forked_active[0].id, m1);
    assert_eq!(forked_active[1].id, m2);
    assert_eq!(forked_active[2].id, m3);

    // Test clone_at_leaf
    let cloned = session.clone_at_leaf().unwrap();
    assert_eq!(cloned.entries().len(), 3); // m1, m2, m4
    assert_eq!(cloned.leaf_id(), Some(m4.as_str()));
    assert_eq!(cloned.header().parent_session, None);
    assert_ne!(cloned.session_id(), session.session_id());

}

#[test]
fn test_list_sessions() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let temp = crate::TempTestDir::new("list_sessions_test");
    let _home = crate::HomeGuard::enter(temp.path(), &_env_lock);
    let temp_dir = temp.path().join("ws");
    create_dir_all(&temp_dir).unwrap();

    // Initially empty
    let empty_list = list_sessions(&temp_dir).unwrap();
    assert!(empty_list.is_empty());

    // Create a default session in that directory
    let sdir = session_dir_for_cwd(&temp_dir).unwrap();
    create_dir_all(&sdir).unwrap();

    let sfile1 = sdir.join("2026-11-10T10-00-00.000Z_session1.jsonl");
    let mut session1 = SessionManager::open_file(&sfile1, &temp_dir).unwrap();
    session1
        .append_entry(SessionEntryKind::SessionInfo {
            name: Some("First Named Session".to_string()),
        })
        .unwrap();
    session1
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Initial prompt for session 1".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let sfile2 = sdir.join("2026-11-12T12-00-00.000Z_session2.jsonl");
    let mut session2 = SessionManager::open_file(&sfile2, &temp_dir).unwrap();
    session2
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Second session prompt".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    // Give the fixtures distinct header timestamps matching their filenames;
    // list_sessions sorts by header timestamp rather than filename or creation order.
    let stamp = |path: &std::path::Path, ts: &str| {
        let raw = std::fs::read_to_string(path).unwrap();
        let (first, rest) = raw.split_once('\n').unwrap();
        let mut hdr: serde_json::Value = serde_json::from_str(first).unwrap();
        hdr["timestamp"] = serde_json::Value::String(ts.to_string());
        std::fs::write(path, format!("{hdr}\n{rest}")).unwrap();
    };
    stamp(&sfile1, "2026-11-10T10:00:00.000Z");
    stamp(&sfile2, "2026-11-12T12:00:00.000Z");

    let sessions = list_sessions(&temp_dir).unwrap();
    assert_eq!(sessions.len(), 2);
    // Newest timestamp first: session2 then session1
    assert_eq!(
        sessions[0].first_prompt.as_deref(),
        Some("Second session prompt")
    );
    assert_eq!(sessions[0].name, None);
    assert_eq!(sessions[1].name.as_deref(), Some("First Named Session"));
    assert_eq!(
        sessions[1].first_prompt.as_deref(),
        Some("Initial prompt for session 1")
    );
}

#[test]
fn test_session_persists_branch_selection_and_recovers_from_corrupt_line() {
    let temp = crate::TempTestDir::new("mehh_session_recover");
    let dir = temp.path();
    let file = dir.join("branch_recover.jsonl");

    let (m1, m3) = {
        let mut s = SessionManager::open_file(&file, dir).unwrap();
        let m1 = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("root".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        let _m2 = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("branch A".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        s.branch_from(&m1).unwrap();
        let m3 = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("branch B".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        // Switch active branch back to m1 WITHOUT appending another message
        s.branch_from(&m1).unwrap();
        (m1, m3)
    };

    // Append a trailing corrupted JSONL line
    {
        let mut f = OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(f, "{{corrupt-trailing-line").unwrap();
    }

    let reopened = SessionManager::open_file(&file, dir).unwrap();
    assert_eq!(reopened.leaf_id(), Some(m1.as_str()));
    assert_eq!(reopened.build_context_messages().len(), 1);
    assert!(reopened.entries().iter().any(|e| e.id == m3));

    // Non-ASCII bytes inside timestamp fractional field must not panic
    let ts = parse_iso8601_or_now("2026-11-12T10:00:00.äöüZ");
    assert!(ts > 0);

}

#[test]
fn export_jsonl_preserves_branch_selection_and_replaces_destination() {
    let temp = crate::TempTestDir::new("export_branch_selection");
    let source = temp.path().join("source.jsonl");
    let backup = temp.path().join("backup.jsonl");

    let (m1, m3) = {
        let mut s = SessionManager::open_file(&source, temp.path()).unwrap();
        let m1 = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("root".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        let _m2 = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("abandoned branch".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        s.branch_from(&m1).unwrap();
        let m3 = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("selected branch".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        // Switch the leaf back to the older message without a later entry.
        s.branch_from(&m1).unwrap();
        (m1, m3)
    };

    // A pre-existing destination must be replaced, not partially rewritten.
    std::fs::write(&backup, b"stale backup content\n").unwrap();
    SessionManager::open_file(&source, temp.path())
        .unwrap()
        .export_jsonl(&backup)
        .unwrap();

    let exported = std::fs::read_to_string(&backup).unwrap();
    assert!(
        exported
            .lines()
            .any(|line| PersistedBranchSelection::parse(line).as_deref() == Some(m1.as_str())),
        "export must emit the persisted branch selection: {exported}"
    );
    assert!(
        !exported.contains("stale backup content"),
        "export must replace the destination with a complete file"
    );

    let reopened = SessionManager::open_file(&backup, temp.path()).unwrap();
    assert_eq!(reopened.leaf_id(), Some(m1.as_str()));
    assert_eq!(reopened.build_context_messages().len(), 1);
    assert!(reopened.entries().iter().any(|e| e.id == m3));
}

#[test]
fn branch_from_does_not_move_leaf_when_persist_fails() {
    let temp = crate::TempTestDir::new("branch_write_order");
    let file = temp.path().join("branch.jsonl");
    let mut session = SessionManager::open_file(&file, temp.path()).unwrap();
    let m1 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("first".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let m2 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("second".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    assert_eq!(session.leaf_id(), Some(m2.as_str()));

    // Turn the file path into a directory so appending the branch
    // selection fails after the file has been closed.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();

    assert!(
        session.branch_from(&m1).is_err(),
        "persisting a branch selection into a directory must fail"
    );
    assert_eq!(
        session.leaf_id(),
        Some(m2.as_str()),
        "failed persist must not change the in-memory leaf"
    );
}

#[test]
fn open_file_reports_skipped_malformed_entry() {
    let temp = crate::TempTestDir::new("skipped_entry_count");
    let file = temp.path().join("skipped.jsonl");
    let (m1, m2) = {
        let mut s = SessionManager::open_file(&file, temp.path()).unwrap();
        let a = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("one".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        let b = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("two".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        (a, b)
    };

    // Header, m1, corrupt line, m2
    let raw = std::fs::read_to_string(&file).unwrap();
    let mut lines: Vec<&str> = raw.lines().collect();
    lines.insert(2, "{not-json");
    std::fs::write(&file, format!("{}\n", lines.join("\n"))).unwrap();

    let reopened = SessionManager::open_file(&file, temp.path()).unwrap();
    assert_eq!(
        reopened.skipped_entries(),
        1,
        "malformed mid-file line must be surfaced, not silently dropped"
    );
    let ids: Vec<&str> = reopened.entries().iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, vec![m1.as_str(), m2.as_str()]);
}

#[test]
fn usage_custom_message_context_edit_and_label_roundtrip() {
    let usage = mehh_ai::Usage {
        input: 100,
        output: 50,
        cache_read: 20,
        cache_write: 10,
        total_tokens: 150,
        cost: Default::default(),
    };
    let usage_entry = SessionEntry {
        id: "entry_usage".to_string(),
        parent_id: None,
        timestamp: "2026-11-15T12:00:00.000Z".to_string(),
        kind: SessionEntryKind::Usage {
            kind: Some("cache_warm".to_string()),
            provider: Some("anthropic".to_string()),
            model: Some("claude-3-5-sonnet".to_string()),
            usage: usage.clone(),
            note: Some("prewarm".to_string()),
        },
    };
    let json_usage = serde_json::to_string(&usage_entry).unwrap();
    assert!(json_usage.contains(r#""type":"usage""#));
    assert!(json_usage.contains(r#""kind":"cache_warm""#));
    let de_usage: SessionEntry = serde_json::from_str(&json_usage).unwrap();
    assert_eq!(de_usage.kind, usage_entry.kind);

    let custom_msg_entry = SessionEntry {
        id: "entry_custom".to_string(),
        parent_id: Some("entry_usage".to_string()),
        timestamp: "2026-11-15T12:01:00.000Z".to_string(),
        kind: SessionEntryKind::CustomMessage {
            display: Some(true),
            custom_type: "notification".to_string(),
            content: UserContent::Text("Build finished".to_string()),
            details: Some(serde_json::json!({ "buildId": "123" })),
        },
    };
    let json_custom = serde_json::to_string(&custom_msg_entry).unwrap();
    assert!(json_custom.contains(r#""type":"custom_message""#));
    assert!(json_custom.contains(r#""customType":"notification""#));
    let de_custom: SessionEntry = serde_json::from_str(&json_custom).unwrap();
    assert_eq!(de_custom.kind, custom_msg_entry.kind);

    let context_edit_entry = SessionEntry {
        id: "entry_edit".to_string(),
        parent_id: Some("entry_custom".to_string()),
        timestamp: "2026-11-15T12:02:00.000Z".to_string(),
        kind: SessionEntryKind::ContextEdit {
            target_id: "target_123".to_string(),
            replacement: Some(ContextEditReplacement {
                content: ContextEditableContent::Text("Edited message content".to_string()),
            }),
        },
    };
    let json_edit = serde_json::to_string(&context_edit_entry).unwrap();
    assert!(json_edit.contains(r#""type":"context_edit""#));
    assert!(json_edit.contains(r#""targetId":"target_123""#));
    let de_edit: SessionEntry = serde_json::from_str(&json_edit).unwrap();
    assert_eq!(de_edit.kind, context_edit_entry.kind);

    let label_entry = SessionEntry {
        id: "entry_label".to_string(),
        parent_id: Some("entry_edit".to_string()),
        timestamp: "2026-11-15T12:03:00.000Z".to_string(),
        kind: SessionEntryKind::Label {
            target_id: "target_123".to_string(),
            label: Some("checkpoint-1".to_string()),
        },
    };
    let json_label = serde_json::to_string(&label_entry).unwrap();
    assert!(json_label.contains(r#""type":"label""#));
    assert!(json_label.contains(r#""targetId":"target_123""#));
    assert!(json_label.contains(r#""label":"checkpoint-1""#));
    let de_label: SessionEntry = serde_json::from_str(&json_label).unwrap();
    assert_eq!(de_label.kind, label_entry.kind);
}

#[test]
fn context_edit_hides_and_replaces_without_mutating_tree() {
    let mut session = SessionManager::in_memory(std::env::temp_dir());

    let m1 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Message 1 to hide".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let m2 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Message 2 to replace".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let _m3 = session
        .append_custom_message(
            "custom_ext",
            UserContent::Text("Custom 3 to keep".to_string()),
            Some(true),
            None,
        )
        .unwrap();

    // 3 messages visible before edits
    let msgs_before = session.build_context_messages();
    assert_eq!(msgs_before.len(), 3);

    // Append ContextEdit hiding m1 (replacement = None)
    session.append_context_edit(&m1, None).unwrap();

    // Append ContextEdit replacing m2 content
    session
        .append_context_edit(
            &m2,
            Some(ContextEditReplacement {
                content: ContextEditableContent::Text("Replaced Message 2".to_string()),
            }),
        )
        .unwrap();

    // Check context messages
    let msgs_after = session.build_context_messages();
    assert_eq!(msgs_after.len(), 2);
    // m1 is hidden, so first message is m2 with replaced content
    match &msgs_after[0] {
        Message::User(u) => assert_eq!(u.content.text(), "Replaced Message 2"),
        _ => panic!("Expected user message"),
    }
    // second message is m3 (custom message projected as User)
    match &msgs_after[1] {
        Message::User(u) => assert_eq!(u.content.text(), "Custom 3 to keep"),
        _ => panic!("Expected user message from custom message"),
    }

    // Tree is intact (contains all entries: m1, m2, m3, edit1, edit2)
    assert_eq!(session.entries().len(), 5);
}

#[test]
fn label_entries_track_latest_bookmark_per_target() {
    let mut session = SessionManager::in_memory(std::env::temp_dir());

    let m1 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Task 1".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let m2 = session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("Task 2".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    // Set label on m1
    session.append_label(&m1, Some("v1.0".to_string())).unwrap();
    // Overwrite label on m1 and set label on m2
    session.append_label(&m1, Some("v2.0".to_string())).unwrap();
    session
        .append_label(&m2, Some("feature".to_string()))
        .unwrap();
    // Clear label on m1 (None)
    session.append_label(&m1, None).unwrap();

    let mut labels = std::collections::HashMap::<String, Option<String>>::new();
    for entry in session.entries() {
        if let SessionEntryKind::Label { target_id, label } = &entry.kind {
            labels.insert(target_id.clone(), label.clone());
        }
    }
    assert_eq!(labels.get(&m1), Some(&None));
    assert_eq!(labels.get(&m2), Some(&Some("feature".to_string())));
}

#[test]
fn test_fork_at_rejects_unknown_target_entry_id() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let temp = crate::TempTestDir::new("fork_reject");
    let _home = crate::HomeGuard::enter(temp.path(), &_env_lock);
    let ws = temp.path().join("ws");
    create_dir_all(&ws).unwrap();
    let session = SessionManager::create_default_file(&ws).unwrap();
    let res = session.fork_at(Some("non_existent_id"));
    match res {
        Err(e) => assert!(e
            .to_string()
            .contains("Target entry ID not found in session: non_existent_id")),
        Ok(_) => panic!("Expected fork_at to fail for non_existent_id"),
    }
}

#[test]
fn test_list_sessions_reflects_latest_renamed_session_name() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let temp = crate::TempTestDir::new("list_rename");
    let _home = crate::HomeGuard::enter(temp.path(), &_env_lock);
    let ws = temp.path().join("ws");
    create_dir_all(&ws).unwrap();
    let mut session = SessionManager::create_default_file(&ws).unwrap();
    session
        .set_session_name(Some("Original Name"))
        .unwrap();
    session
        .set_session_name(Some("Renamed Name"))
        .unwrap();

    let list = list_sessions(&ws).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name.as_deref(), Some("Renamed Name"));
}

#[test]
fn list_sessions_parses_escaped_quotes_and_backslashes_in_session_name() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let temp = crate::TempTestDir::new("list_escaped_name");
    let _home = crate::HomeGuard::enter(temp.path(), &_env_lock);
    let ws = temp.path().join("ws");
    create_dir_all(&ws).unwrap();
    let mut session = SessionManager::create_default_file(&ws).unwrap();

    session
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("initial prompt".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let name = "Fix \"auth\" bug in D:\\Mehhcode";
    session.set_session_name(Some(name)).unwrap();

    let list = list_sessions(&ws).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name.as_deref(), Some(name));
    assert_eq!(list[0].entry_count, 2);
}

#[test]
fn parse_iso8601_fractional_seconds_pads_right() {
    assert_eq!(parse_iso8601_or_now("1970-01-01T00:00:00.5Z"), 500);
    assert_eq!(parse_iso8601_or_now("1970-01-01T00:00:00.25Z"), 250);
    assert_eq!(parse_iso8601_or_now("1970-01-01T00:00:00.125Z"), 125);
    assert_eq!(parse_iso8601_or_now("1970-01-01T00:00:00.1234Z"), 123);
}

#[test]
fn branch_from_after_truncated_tail_survives_reopen() {
    let temp = crate::TempTestDir::new("branch_truncated_tail");
    let file = temp.path().join("branch_truncated.jsonl");

    let (m1, m2) = {
        let mut s = SessionManager::open_file(&file, temp.path()).unwrap();
        let m1 = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("first".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        let m2 = s
            .append_message(Message::User(UserMessage {
                content: UserContent::Text("second".to_string()),
                timestamp: now_ms(),
            }))
            .unwrap();
        (m1, m2)
    };

    {
        let mut f = OpenOptions::new().append(true).open(&file).unwrap();
        write!(f, "{{\"id\":\"fragment\"").unwrap();
    }

    let mut reopened = SessionManager::open_file(&file, temp.path()).unwrap();
    assert_eq!(reopened.leaf_id(), Some(m2.as_str()));
    assert_eq!(reopened.build_context_messages().len(), 2);

    reopened.branch_from(&m1).unwrap();

    let final_session = SessionManager::open_file(&file, temp.path()).unwrap();
    assert_eq!(final_session.leaf_id(), Some(m1.as_str()));
    assert_eq!(final_session.build_context_messages().len(), 1);
}

#[test]
fn test_list_sessions_skips_empty_user_message_for_first_prompt_and_trims_whitespace_name() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let temp = crate::TempTestDir::new("list_empty_prompt");
    let _home = crate::HomeGuard::enter(temp.path(), &_env_lock);
    let ws = temp.path().join("ws");
    create_dir_all(&ws).unwrap();
    let mut session = SessionManager::create_default_file(&ws).unwrap();
    session.set_session_name(Some("   ")).unwrap();

    // First user message is whitespace
    session
        .append_entry(SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("   \n  ".to_string()),
                timestamp: now_ms(),
            }),
        })
        .unwrap();

    // Second user message has real text
    session
        .append_entry(SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("Actual user goal here".to_string()),
                timestamp: now_ms(),
            }),
        })
        .unwrap();

    let list = list_sessions(&ws).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, None);
    assert_eq!(
        list[0].first_prompt.as_deref(),
        Some("Actual user goal here")
    );
}

#[test]
fn truncated_tail_does_not_corrupt_appended_entry() {
    let temp = crate::TempTestDir::new("mehh_trunc_tail");
    let dir = temp.path();
    let file = dir.join("truncated.jsonl");

    // A valid session with one real entry.
    let real_id = {
        let mut s = SessionManager::open_file(&file, dir).unwrap();
        s.append_message(Message::User(UserMessage {
            content: UserContent::Text("real entry".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap()
    };

    // Simulate a crash-truncated final line: valid JSON prefix, no newline.
    {
        let mut f = OpenOptions::new().append(true).open(&file).unwrap();
        write!(f, "{{\"id\":\"fragment\"").unwrap();
    }

    // Reopen: the fragment is skipped, the real entry survives.
    let mut reopened = SessionManager::open_file(&file, dir).unwrap();
    assert!(reopened.get_entry(&real_id).is_some());
    assert_eq!(reopened.entries().len(), 1);

    // Append a new entry. Without the fix this concatenates onto the
    // unterminated fragment, so BOTH the fragment line and the new entry
    // become unparseable on the next open.
    let new_id = reopened
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("appended after truncation".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    let final_session = SessionManager::open_file(&file, dir).unwrap();
    assert!(
        final_session.get_entry(&new_id).is_some(),
        "the appended entry must survive reopening a file with a truncated tail"
    );
    assert!(
        final_session.get_entry(&real_id).is_some(),
        "the earlier valid entry must also survive"
    );

}

#[test]
fn cyclic_parent_ids_do_not_hang_context_projection() {
    let msgs = run_with_timeout(|| cyclic_session().build_context_messages());
    assert!(
        msgs.len() <= 2,
        "a parentId cycle must be traversed at most once per id, got {} messages",
        msgs.len()
    );
}

#[test]
fn cyclic_parent_ids_do_not_overflow_tree_builders() {
    let tree = run_with_timeout(|| {
        let s = cyclic_session();
        s.build_tree()
    });
    assert_eq!(
        tree.len(),
        2,
        "nodes trapped in a detached parentId cycle must still appear in the tree, got {tree:?}"
    );
    assert!(tree.iter().any(|n| n.depth == 0 && n.entry_id == "A"));
}

#[test]
fn compaction_falls_back_to_full_history_when_first_kept_id_missing() {
    let mut s = SessionManager::in_memory(std::env::temp_dir());

    let _earlier_id = s
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("earlier message".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();

    // A Compaction referencing an id that does not exist on the active path.
    s.append_entry(SessionEntryKind::Compaction {
        summary: "summary of history".to_string(),
        first_kept_entry_id: "does_not_exist".to_string(),
        tokens_before: 100,
    })
    .unwrap();

    let msgs = s.build_context_messages();
    assert!(
        msgs.iter().any(|m| matches!(
            m,
            Message::User(u) if u.content.text() == "earlier message"
        )),
        "earlier messages must stay in context when firstKeptEntryId cannot be found"
    );
}

#[test]
fn invalid_calendar_timestamps_fall_back_to_now() {
    let before = now_ms();
    for bad in [
        "2026-13-01T10:00:00.000Z", // month > 12
        "2026-00-01T10:00:00.000Z", // month 0
        "2026-02-30T10:00:00.000Z", // day out of range for February
        "2026-04-31T10:00:00.000Z", // day out of range for April
        "2026-01-00T10:00:00.000Z", // day 0
        "2025-02-29T10:00:00.000Z", // Feb 29 in a non-leap year
        "2026-01-01T24:00:00.000Z", // hour 24
        "2026-01-01T10:60:00.000Z", // minute 60
        "2026-01-01T10:00:60.000Z", // second 60
    ] {
        let got = parse_iso8601_or_now(bad);
        assert!(
            got >= before && got <= now_ms(),
            "invalid timestamp {bad} should fall back to now_ms(), got {got}"
        );
    }
}

#[test]
fn valid_calendar_timestamp_parses_exactly() {
    assert_eq!(parse_iso8601_or_now("1970-01-01T00:00:00.000Z"), 0);
    assert_eq!(
        parse_iso8601_or_now("2026-11-12T13:17:17.000Z"),
        1_794_489_437_000
    );
    assert_eq!(
        parse_iso8601_or_now("2024-02-29T10:00:00.000Z"),
        1_709_200_800_000
    );
}

#[test]
fn open_existing_file_refuses_missing_path_without_creating_it() {
    let temp = crate::TempTestDir::new("open_existing");
    let missing = temp.path().join("does_not_exist.jsonl");
    let err = SessionManager::open_existing_file(&missing, temp.path());
    assert!(err.is_err(), "open_existing_file must fail on missing file");
    assert!(!missing.exists(), "open_existing_file must not create missing file");
}

#[test]
fn open_file_skips_duplicate_entry_ids() {
    let temp = crate::TempTestDir::new("dup_ids");
    let file = temp.path().join("dup.jsonl");
    let m1 = {
        let mut s = SessionManager::open_file(&file, temp.path()).unwrap();
        s.append_message(Message::User(UserMessage {
            content: UserContent::Text("first".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap()
    };
    let raw = std::fs::read_to_string(&file).unwrap();
    let entry_line = raw.lines().nth(1).unwrap();
    std::fs::write(&file, format!("{raw}{entry_line}\n")).unwrap();

    let reopened = SessionManager::open_file(&file, temp.path()).unwrap();
    assert_eq!(reopened.entries().len(), 1);
    assert_eq!(reopened.skipped_entries(), 1);
    assert_eq!(reopened.entries()[0].id, m1);
}

#[test]
fn build_tree_handles_deep_chains_and_detached_cycles() {
    let mut s = SessionManager::in_memory(std::env::temp_dir());
    let mk = |id: &str, parent: Option<&str>| SessionEntry {
        id: id.to_string(),
        parent_id: parent.map(str::to_string),
        timestamp: "2026-01-01T00:00:00.000Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text(id.to_string()),
                timestamp: now_ms(),
            }),
        },
    };
    // Rooted chain R -> A -> B plus a detached cycle C <-> D that no root
    // reaches, plus a deep linear chain below (no stack overflow).
    s.entries = vec![
        mk("R", None),
        mk("A", Some("R")),
        mk("B", Some("A")),
        mk("C", Some("D")),
        mk("D", Some("C")),
    ];
    s.by_id.insert("R".into(), 0);
    s.by_id.insert("A".into(), 1);
    s.by_id.insert("B".into(), 2);
    s.by_id.insert("C".into(), 3);
    s.by_id.insert("D".into(), 4);
    s.leaf_id = Some("B".into());
    let tree = run_with_timeout(move || s.build_tree());
    assert_eq!(tree.len(), 5, "detached cycle nodes must not be dropped: {tree:?}");
    assert!(tree.iter().any(|n| n.depth == 0 && n.entry_id == "C"));

    let mut deep = SessionManager::in_memory(std::env::temp_dir());
    for i in 0..5000usize {
        let id = format!("e{i}");
        let parent = if i == 0 {
            None
        } else {
            Some(format!("e{}", i - 1))
        };
        deep.by_id.insert(id.clone(), i);
        deep.entries.push(mk(&id, parent.as_deref()));
    }
    deep.leaf_id = Some("e4999".into());
    let deep_tree = run_with_timeout(move || deep.build_tree());
    assert_eq!(deep_tree.len(), 5000);
}

#[test]
fn context_edit_cleans_up_orphaned_tool_calls_and_tool_results() {
    let mut s = SessionManager::in_memory(std::env::temp_dir());
    s.append_message(Message::User(UserMessage {
        content: UserContent::Text("run tools".into()),
        timestamp: now_ms(),
    }))
    .unwrap();

    let ast_id = s
        .append_message(Message::Assistant(mehh_ai::faux_tool_call_message(vec![
            mehh_ai::faux_tool_call("c1", "read", serde_json::json!({"path": "a.rs"})),
            mehh_ai::faux_tool_call("c2", "read", serde_json::json!({"path": "b.rs"})),
        ])))
        .unwrap();
    let tr1_id = s
        .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "c1".into(),
            tool_name: "read".into(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: "a".into(),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: now_ms(),
        }))
        .unwrap();
    let _tr2_id = s
        .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "c2".into(),
            tool_name: "read".into(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: "b".into(),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: now_ms(),
        }))
        .unwrap();

    // Hide ToolResult c1 -> Assistant must drop ToolCall c1 while keeping ToolCall c2 + ToolResult c2.
    s.append_context_edit(&tr1_id, None).unwrap();
    let msgs = s.build_context_messages();
    assert_eq!(msgs.len(), 3); // User, Assistant(c2), ToolResult(c2)
    match &msgs[1] {
        Message::Assistant(a) => {
            let calls = a.tool_calls();
            let ids: Vec<&str> = calls.iter().map(|tc| tc.id.as_str()).collect();
            assert_eq!(ids, vec!["c2"]);
        }
        other => panic!("expected assistant, got {other:?}"),
    }

    // Now hide the Assistant message too -> ToolResult c2 must also be removed as orphaned.
    s.append_context_edit(&ast_id, None).unwrap();
    let msgs2 = s.build_context_messages();
    assert_eq!(msgs2.len(), 1); // Only User remains
}

#[test]
fn open_existing_file_and_export_to_target_resolve_relative_to_cwd_without_creating_missing() {
    let dir = crate::TempTestDir::new("session_rel_cwd");
    let existing_path = dir.path().join("saved.jsonl");
    let mut sm = SessionManager::open_file(&existing_path, dir.path()).unwrap();
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("hello".into()),
        timestamp: now_ms(),
    }))
    .unwrap();

    let opened = SessionManager::open_existing_file(Path::new("saved.jsonl"), dir.path())
        .expect("relative existing session should resolve against cwd");
    assert_eq!(opened.session_id(), sm.session_id());

    export_session_to_target(
        Path::new("saved.jsonl"),
        Some(Path::new("exported.jsonl")),
        dir.path(),
    )
    .expect("export_session_to_target should resolve both input and output relative to cwd");
    assert!(dir.path().join("exported.jsonl").exists());

    let missing = Path::new("does_not_exist.jsonl");
    assert!(
        export_session_to_target(missing, Some(Path::new("out.jsonl")), dir.path()).is_err(),
        "export_session_to_target must fail on missing input"
    );
    assert!(
        !dir.path().join(missing).exists(),
        "export_session must not create missing input file"
    );
}

#[test]
fn build_context_messages_inserts_user_bridge_when_compacted_kept_starts_with_assistant() {
    let mut s = SessionManager::in_memory(std::env::temp_dir());
    let _u1 = s
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("initial prompt".into()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let a1 = s
        .append_message(Message::Assistant(mehh_ai::faux_assistant_message(
            "assistant first kept",
        )))
        .unwrap();
    s.append_entry(SessionEntryKind::Compaction {
        summary: "summary".into(),
        first_kept_entry_id: a1,
        tokens_before: 1000,
    })
    .unwrap();

    let msgs = s.build_context_messages();
    assert_eq!(msgs.len(), 3);
    assert!(matches!(msgs[0], Message::System(_)));
    assert!(
        matches!(msgs[1], Message::User(_)),
        "expected leading User bridge before Assistant message after compaction, got {msgs:?}"
    );
    assert!(matches!(msgs[2], Message::Assistant(_)));
}

#[test]
fn create_file_with_id_writes_exact_header_id_and_preserves_open_file() {
    let dir = crate::TempTestDir::new("create_file_with_id");
    let file = dir.path().join("custom_id_session.jsonl");
    let mut sm =
        SessionManager::create_file_with_id(&file, dir.path(), "custom-session-123").unwrap();
    assert_eq!(sm.session_id(), "custom-session-123");
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("hello".into()),
        timestamp: now_ms(),
    }))
    .unwrap();

    let reopened = SessionManager::open_file(&file, dir.path()).unwrap();
    assert_eq!(reopened.session_id(), "custom-session-123");
    assert_eq!(reopened.entries().len(), 1);
}

#[test]
fn append_entries_chains_parent_ids_and_is_atomic_on_error() {
    let dir = crate::TempTestDir::new("append_entries_atomic");
    let file = dir.path().join("batch_session.jsonl");
    let mut sm = SessionManager::open_file(&file, dir.path()).unwrap();

    let ids = sm
        .append_entries([
            SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text("u1".into()),
                    timestamp: now_ms(),
                }),
            },
            SessionEntryKind::Message {
                message: Message::Assistant(mehh_ai::faux_assistant_message("a1")),
            },
            SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text("u2".into()),
                    timestamp: now_ms(),
                }),
            },
        ])
        .unwrap();

    assert_eq!(ids.len(), 3);
    assert_eq!(sm.entries().len(), 3);
    assert_eq!(sm.leaf_id(), Some(ids[2].as_str()));
    assert_eq!(sm.entries()[0].parent_id, None);
    assert_eq!(sm.entries()[1].parent_id.as_deref(), Some(ids[0].as_str()));
    assert_eq!(sm.entries()[2].parent_id.as_deref(), Some(ids[1].as_str()));

    let reopened = SessionManager::open_file(&file, dir.path()).unwrap();
    assert_eq!(reopened.entries().len(), 3);
    assert_eq!(reopened.leaf_id(), Some(ids[2].as_str()));

    // Point file_path to an existing directory so open fails; memory must remain untouched.
    let mut failing = SessionManager::open_file(&file, dir.path()).unwrap();
    let blocked_dir = dir.path().join("blocked_dir");
    std::fs::create_dir_all(&blocked_dir).unwrap();
    failing.file_path = Some(blocked_dir);
    let err = failing.append_entries([SessionEntryKind::Message {
        message: Message::User(UserMessage {
            content: UserContent::Text("fail".into()),
            timestamp: now_ms(),
        }),
    }]);
    assert!(err.is_err());
    assert_eq!(failing.entries().len(), 3);
    assert_eq!(failing.leaf_id(), Some(ids[2].as_str()));
}

#[test]
fn i9_1_i9_4_i10_6_m10_1_session_integrity_and_roundtrips() {
    // [M10.1] Timezone offsets and malformed suffixes.
    assert_eq!(
        parse_iso8601_or_now("2026-11-12T13:17:17.000+02:00"),
        parse_iso8601_or_now("2026-11-12T11:17:17.000Z"),
        "+02:00 offset must convert cleanly to UTC epoch ms"
    );
    assert_eq!(
        parse_iso8601_or_now("1970-01-01T00:00:00z"),
        0,
        "lowercase z suffix must be accepted"
    );
    assert!(
        parse_iso8601_or_now("1970-01-01T00:00:00:99Z") > 1_000_000_000_000,
        "trailing extra colon segment must fall back to now_ms()"
    );

    // [I10.6] ContextEditableContent JSON roundtrip preserves multi-block Assistant signatures and empty vec.
    let edited = ContextEditableContent::Assistant(vec![
        mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
            text: "part 1".to_string(),
            text_signature: Some("sig-1".to_string()),
        }),
        mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
            text: "part 2".to_string(),
            text_signature: None,
        }),
    ]);
    let decoded: ContextEditableContent =
        serde_json::from_str(&serde_json::to_string(&edited).unwrap()).unwrap();
    let roundtripped = decoded.to_assistant_content();
    assert_eq!(roundtripped.len(), 2);
    match &roundtripped[0] {
        mehh_ai::AssistantContentBlock::Text(t) => {
            assert_eq!(t.text, "part 1");
            assert_eq!(t.text_signature.as_deref(), Some("sig-1"));
        }
        other => panic!("expected text block, got {other:?}"),
    }
    let empty_decoded: ContextEditableContent =
        serde_json::from_str(&serde_json::to_string(&ContextEditableContent::Assistant(Vec::new())).unwrap())
            .unwrap();
    assert!(empty_decoded.to_assistant_content().is_empty());

    // [I9.1b] Orphaned ToolResult must be stripped even with zero ContextEdit entries.
    let mut sm_orphan = SessionManager::in_memory(std::path::Path::new("."));
    sm_orphan
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("hi".into()),
            timestamp: 1,
        }))
        .unwrap();
    sm_orphan
        .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "missing-call".into(),
            tool_name: "read".into(),
            content: vec![],
            details: None,
            is_error: false,
            duration_ms: None,
            usage: None,
            timestamp: 2,
        }))
        .unwrap();
    let built = sm_orphan.build_context_messages();
    assert_eq!(
        built.len(),
        1,
        "orphaned ToolResult must be pruned even without ContextEdits: {built:?}"
    );

    // [I9.4b & c] fork_at/clone_at_leaf keep same directory (or in-memory), new_session clears parent_session.
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let dir = crate::TempTestDir::new("i9_4_session_fork");
    let home = dir.path().join("home");
    let custom_dir = home.join("custom_sessions");
    create_dir_all(&custom_dir).unwrap();
    let _home_guard = crate::HomeGuard::enter(&home, &_env_lock);

    let mut sm = SessionManager::open_file(custom_dir.join("base.jsonl"), &home).unwrap();
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("u1".into()),
        timestamp: 10,
    }))
    .unwrap();
    let mut forked = sm.fork_at(None).unwrap();
    assert_eq!(
        forked.file_path().and_then(|p| p.parent()),
        Some(custom_dir.as_path()),
        "fork_at must write into the session's own directory, not ~/.mehh/sessions"
    );
    let cloned = sm.clone_at_leaf().unwrap();
    assert_eq!(
        cloned.file_path().and_then(|p| p.parent()),
        Some(custom_dir.as_path()),
        "clone_at_leaf must write into the session's own directory"
    );

    assert!(forked.header().parent_session.is_some());
    forked.new_session().unwrap();
    assert_eq!(
        forked.header().parent_session,
        None,
        "new_session after fork must clear parent_session"
    );

    let mem_sm = SessionManager::in_memory(&home);
    assert_eq!(mem_sm.fork_at(None).unwrap().file_path(), None);
    assert_eq!(mem_sm.clone_at_leaf().unwrap().file_path(), None);
}

#[test]
fn wave4a_list_sessions_resolves_branched_name_and_guards_iso_year_overflow() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let dir = crate::TempTestDir::new("wave4a_session_branch_name");
    let home = dir.path().join("home");
    let ws = home.join("ws");
    create_dir_all(&ws).unwrap();
    let _home_guard = crate::HomeGuard::enter(&home, &_env_lock);

    let mut sm = SessionManager::create_default_file(&ws).unwrap();
    let root = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("root prompt".into()),
            timestamp: 10,
        }))
        .unwrap();
    sm.append_entry(SessionEntryKind::SessionInfo {
        name: Some("Abandoned Branch Name".to_string()),
    })
    .unwrap();
    sm.branch_from(&root).unwrap();
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("active branch msg".into()),
        timestamp: 20,
    }))
    .unwrap();

    let listed = list_sessions(&ws).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        listed[0].name, None,
        "list_sessions must ignore SessionInfo on abandoned branch"
    );

    sm.append_entry(SessionEntryKind::SessionInfo {
        name: Some("Active Branch Name".to_string()),
    })
    .unwrap();
    let listed2 = list_sessions(&ws).unwrap();
    assert_eq!(listed2[0].name.as_deref(), Some("Active Branch Name"));

    // Extreme year must fall back cleanly instead of overflowing i64 arithmetic.
    let parsed_extreme = parse_iso8601_or_now("9999999999999-01-01T00:00:00Z");
    assert!(parsed_extreme > 0);
}

#[test]
fn create_default_file_is_lazy_until_first_entry_or_session_name() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let dir = crate::TempTestDir::new("lazy_default_session");
    let home = dir.path().join("home");
    let ws = home.join("ws");
    create_dir_all(&ws).unwrap();
    let _home_guard = crate::HomeGuard::enter(&home, &_env_lock);

    let mut sm = SessionManager::create_default_file(&ws).unwrap();
    let planned_path = sm
        .file_path()
        .expect("lazy default session must reserve file_path")
        .to_path_buf();
    assert!(
        !planned_path.exists(),
        "create_default_file must not write to disk before first entry"
    );

    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("hello lazy".to_string()),
        timestamp: 100,
    }))
    .unwrap();
    assert!(
        planned_path.exists(),
        "first append_message must materialize header + entry on disk"
    );

    let raw = std::fs::read_to_string(&planned_path).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 2, "expected header + 1 entry line, got {lines:?}");
    let header: SessionHeader = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(header.id, sm.session_id());
    let entry: SessionEntry = serde_json::from_str(lines[1]).unwrap();
    assert!(matches!(entry.kind, SessionEntryKind::Message { .. }));

    let listed = list_sessions(&ws).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, sm.session_id());
}

#[test]
fn lazy_session_persists_on_set_session_name_and_skips_disk_on_zero_turn_drop() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let dir = crate::TempTestDir::new("lazy_session_name_drop");
    let home = dir.path().join("home");
    let ws = home.join("ws");
    create_dir_all(&ws).unwrap();
    let _home_guard = crate::HomeGuard::enter(&home, &_env_lock);

    let unused = SessionManager::create_default_file(&ws).unwrap();
    let unused_path = unused.file_path().unwrap().to_path_buf();
    let fork_of_unused = unused.fork_at(None).unwrap();
    assert_eq!(fork_of_unused.header().parent_session, None);
    drop(fork_of_unused);
    drop(unused);
    assert!(
        !unused_path.exists(),
        "dropping an unused lazy session must leave zero files on disk"
    );
    assert!(list_sessions(&ws).unwrap().is_empty());

    let sess_dir = home.join("dir_sessions");
    create_dir_all(&sess_dir).unwrap();
    let mut named = SessionManager::create_file_in_dir(&sess_dir, &ws).unwrap();
    let named_path = named.file_path().unwrap().to_path_buf();
    assert!(!named_path.exists());

    named.set_session_name(Some("Named Early")).unwrap();
    assert!(named_path.exists());
    let listed = list_sessions_in_dir(&sess_dir).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name.as_deref(), Some("Named Early"));
}

#[test]
fn estimate_effective_context_tokens_matches_build_context_without_cloning() {
    let dir = crate::TempTestDir::new("session_est_tokens");
    let mut sm = SessionManager::in_memory(dir.path());
    let u1 = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("hello there world".to_string()),
            timestamp: 10,
        }))
        .unwrap();
    let mut ast = mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
        "c1",
        "read",
        serde_json::json!({ "path": "a.rs" }),
    )]);
    ast.usage.input = 500;
    ast.usage.cache_read = 100;
    sm.append_message(Message::Assistant(ast)).unwrap();
    let tr1 = sm
        .append_message(Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: "c1".to_string(),
            tool_name: "read".to_string(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(
                mehh_ai::TextContent {
                    text: "file body contents".to_string(),
                    text_signature: None,
                },
            )],
            details: None,
            is_error: false,
            timestamp: 11,
            duration_ms: None,
            usage: None,
        }))
        .unwrap();

    let check_parity = |mgr: &SessionManager| {
        let overhead = 420;
        let built = mgr.build_context_messages();
        let active = mgr.active_path_entries();
        let expected = crate::compaction::effective_context_tokens_for_entries(
            &active, &built, overhead,
        );
        assert_eq!(mgr.estimate_effective_context_tokens(overhead), expected);
    };

    check_parity(&sm);

    // ContextEdit omitting tool result triggers orphaned cleanup parity
    sm.append_context_edit(&tr1, None).unwrap();
    check_parity(&sm);

    // Compaction boundary ignores pre-compaction provider usage just like effective_context_tokens_for_entries
    sm.append_entry(SessionEntryKind::Compaction {
        summary: "compacted summary".to_string(),
        first_kept_entry_id: u1,
        tokens_before: 900,
    })
    .unwrap();
    check_parity(&sm);
}

#[test]
fn active_context_has_working_checklist_matches_build_context_across_compaction_and_edits() {
    const CHECKLIST: &str = "<working_checklist>\nActive tasks:\n- [ ] Keep me\n</working_checklist>";
    let dir = crate::TempTestDir::new("active_checklist_parity");
    let mut sm = SessionManager::in_memory(dir.path());

    let assert_parity = |mgr: &SessionManager, expected: bool, label: &str| {
        let built = mgr.build_context_messages();
        let expected_from_built =
            crate::agent_session::last_working_checklist_in_messages(&built).is_some();
        assert_eq!(
            expected_from_built, expected,
            "{label}: build_context_messages checklist presence mismatch"
        );
        assert_eq!(
            mgr.active_context_has_working_checklist(),
            expected_from_built,
            "{label}: active_context_has_working_checklist must match build_context_messages"
        );
    };

    let mk_tool_call_ast = |call_id: &str| {
        let mut ast = mehh_ai::faux_assistant_message("calling tool");
        ast.content.push(mehh_ai::AssistantContentBlock::ToolCall(
            mehh_ai::ToolCall {
                id: call_id.to_string(),
                name: "read".to_string(),
                arguments: serde_json::Map::new(),
                arguments_error: None,
                thought_signature: None,
            },
        ));
        Message::Assistant(ast)
    };
    let mk_tool_result = |call_id: &str, text: String| {
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: call_id.to_string(),
            tool_name: "read".to_string(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(
                mehh_ai::TextContent {
                    text,
                    text_signature: None,
                },
            )],
            details: None,
            is_error: false,
            timestamp: 20,
            duration_ms: None,
            usage: None,
        })
    };

    assert_parity(&sm, false, "empty session");

    let _u_old = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("old\n\n{CHECKLIST}")),
            timestamp: 10,
        }))
        .unwrap();
    assert_parity(&sm, true, "user with checklist");

    let u_kept = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text(format!("kept\n\n{CHECKLIST}")),
            timestamp: 11,
        }))
        .unwrap();
    let a_post = sm
        .append_message(Message::Assistant(mehh_ai::faux_assistant_message("ack")))
        .unwrap();

    // (a) <working_checklist> inside first_kept_pos..comp_pos right after Compaction.
    sm.append_entry(SessionEntryKind::Compaction {
        summary: "summary 1".to_string(),
        first_kept_entry_id: u_kept,
        tokens_before: 500,
    })
    .unwrap();
    assert_parity(&sm, true, "checklist in first_kept_pos..comp_pos");

    // Compaction advancing past u_kept drops the checklist.
    sm.append_entry(SessionEntryKind::Compaction {
        summary: "summary 2".to_string(),
        first_kept_entry_id: a_post,
        tokens_before: 700,
    })
    .unwrap();
    assert_parity(&sm, false, "compaction dropped checklist");

    // (b) CustomMessage carrying a checklist, then omitted via ContextEdit(..., None).
    let cm = sm
        .append_entry(SessionEntryKind::CustomMessage {
            display: Some(true),
            custom_type: "reminder".to_string(),
            content: UserContent::Text(format!("custom note\n\n{CHECKLIST}")),
            details: None,
        })
        .unwrap();
    assert_parity(&sm, true, "custom message carrying checklist");

    sm.append_context_edit(&cm, None).unwrap();
    assert_parity(&sm, false, "custom message hidden via ContextEdit::None");

    // CustomMessage replaced via ContextEdit::Some with checklist, then replaced with plain text.
    let cm_plain = sm
        .append_entry(SessionEntryKind::CustomMessage {
            display: Some(true),
            custom_type: "reminder".to_string(),
            content: UserContent::Text("plain custom".to_string()),
            details: None,
        })
        .unwrap();
    sm.append_context_edit(
        &cm_plain,
        Some(ContextEditReplacement {
            content: ContextEditableContent::Text(format!("edited\n\n{CHECKLIST}")),
        }),
    )
    .unwrap();
    assert_parity(&sm, true, "custom message replaced with checklist");

    sm.append_context_edit(
        &cm_plain,
        Some(ContextEditReplacement {
            content: ContextEditableContent::Text("plain again".to_string()),
        }),
    )
    .unwrap();
    assert_parity(&sm, false, "custom message edited back to plain");

    // (c) Orphaned ToolResult carrying a checklist whose parent Assistant was deleted by ContextEdit::None.
    let a_tc1 = sm.append_message(mk_tool_call_ast("tc_1")).unwrap();
    sm.append_message(mk_tool_result("tc_1", format!("out1\n\n{CHECKLIST}")))
        .unwrap();
    assert_parity(&sm, true, "paired tool result with checklist");

    sm.append_context_edit(&a_tc1, None).unwrap();
    assert_parity(&sm, false, "orphaned tool result after Assistant ContextEdit::None");

    // Extra: ContextEdit::Some replacing an Assistant (which had a ToolCall) with plain text
    // orphans its subsequent ToolResult carrying <working_checklist>.
    let a_tc2 = sm.append_message(mk_tool_call_ast("tc_2")).unwrap();
    sm.append_message(mk_tool_result("tc_2", format!("out2\n\n{CHECKLIST}")))
        .unwrap();
    assert_parity(&sm, true, "second paired tool result with checklist");

    sm.append_context_edit(
        &a_tc2,
        Some(ContextEditReplacement {
            content: ContextEditableContent::Text("plain assistant reply".to_string()),
        }),
    )
    .unwrap();
    assert_parity(
        &sm,
        false,
        "orphaned tool result after Assistant replaced with plain text via ContextEdit::Some",
    );
}

#[tokio::test]
async fn branch_from_async_persists_lazy_and_hot_paths_and_leaves_leaf_unchanged_on_error() {
    let temp = crate::TempTestDir::new("branch_from_async");

    // 1. Lazy session (!header_persisted) path
    let mut lazy = SessionManager::create_file_in_dir(temp.path(), temp.path()).unwrap();
    let lazy_path = lazy.file_path().unwrap().to_path_buf();
    let e1 = SessionEntry {
        id: Uuid::now_v7().to_string(),
        parent_id: None,
        timestamp: now_iso8601(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("lazy one".to_string()),
                timestamp: now_ms(),
            }),
        },
    };
    let e1_id = e1.id.clone();
    let e2 = SessionEntry {
        id: Uuid::now_v7().to_string(),
        parent_id: Some(e1_id.clone()),
        timestamp: now_iso8601(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("lazy two".to_string()),
                timestamp: now_ms(),
            }),
        },
    };
    let e2_id = e2.id.clone();
    lazy.by_id.insert(e1_id.clone(), 0);
    lazy.by_id.insert(e2_id.clone(), 1);
    lazy.entries.push(e1);
    lazy.entries.push(e2);
    lazy.leaf_id = Some(e2_id.clone());
    assert!(!lazy.header_persisted);
    assert!(!lazy_path.exists());

    lazy.branch_from_async(&e1_id).await.unwrap();
    assert!(lazy.header_persisted);
    assert!(!lazy.needs_leading_newline);
    assert_eq!(lazy.leaf_id(), Some(e1_id.as_str()));
    assert!(lazy_path.exists());
    let reopened_lazy = SessionManager::open_file(&lazy_path, temp.path()).unwrap();
    assert_eq!(reopened_lazy.leaf_id(), Some(e1_id.as_str()));
    assert_eq!(reopened_lazy.entries().len(), 2);

    // 2. Hot path (header_persisted == true) and failure recovery
    let hot_path = temp.path().join("hot.jsonl");
    let mut hot = SessionManager::open_file(&hot_path, temp.path()).unwrap();
    let m1 = hot
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("first".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    let m2 = hot
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("second".to_string()),
            timestamp: now_ms(),
        }))
        .unwrap();
    assert!(hot.header_persisted);

    hot.branch_from_async(&m1).await.unwrap();
    assert_eq!(hot.leaf_id(), Some(m1.as_str()));
    assert!(!hot.needs_leading_newline);
    let reopened_hot = SessionManager::open_file(&hot_path, temp.path()).unwrap();
    assert_eq!(reopened_hot.leaf_id(), Some(m1.as_str()));

    // Unknown entry ID must error without mutating leaf
    assert!(hot.branch_from_async("missing-id").await.is_err());
    assert_eq!(hot.leaf_id(), Some(m1.as_str()));

    // Replace file with directory so append fails; leaf stays m1 and needs_leading_newline stays true.
    std::fs::remove_file(&hot_path).unwrap();
    std::fs::create_dir(&hot_path).unwrap();
    assert!(hot.branch_from_async(&m2).await.is_err());
    assert_eq!(hot.leaf_id(), Some(m1.as_str()));
    assert!(hot.needs_leading_newline);
}

#[test]
fn shared_projection_helpers_match_compaction_and_branch_edits() {
    use std::collections::HashSet;

    let mut sm = SessionManager::in_memory(std::env::temp_dir());
    let _u0 = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("pre-compaction dropped".to_string()),
            timestamp: 1,
        }))
        .unwrap();
    let u1 = sm
        .append_message(Message::User(UserMessage {
            content: UserContent::Text("kept user original".to_string()),
            timestamp: 2,
        }))
        .unwrap();

    let mut a1_ast = mehh_ai::faux_tool_call_message(vec![
        mehh_ai::faux_tool_call("tc_keep", "read", serde_json::json!({ "path": "a.rs" })),
        mehh_ai::faux_tool_call("tc_drop_result", "read", serde_json::json!({ "path": "b.rs" })),
    ]);
    a1_ast.timestamp = 3;
    let _a1 = sm.append_message(Message::Assistant(a1_ast)).unwrap();

    let mk_tool_result = |call_id: &str, text: &str, ts: i64| {
        Message::ToolResult(mehh_ai::ToolResultMessage {
            tool_call_id: call_id.to_string(),
            tool_name: "read".to_string(),
            content: vec![mehh_ai::ToolResultContentBlock::Text(mehh_ai::TextContent {
                text: text.to_string(),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            timestamp: ts,
            duration_ms: None,
            usage: None,
        })
    };

    let _tr_keep = sm
        .append_message(mk_tool_result("tc_keep", "kept result", 4))
        .unwrap();
    let tr_drop = sm
        .append_message(mk_tool_result("tc_drop_result", "dropped result", 5))
        .unwrap();

    let mut a2_ast = mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
        "tc_orphan_only",
        "read",
        serde_json::json!({ "path": "c.rs" }),
    )]);
    a2_ast.content.retain(|b| {
        matches!(b, mehh_ai::AssistantContentBlock::ToolCall(_))
    });
    a2_ast.timestamp = 6;
    let _a2 = sm.append_message(Message::Assistant(a2_ast)).unwrap();
    let tr_orphan_only = sm
        .append_message(mk_tool_result("tc_orphan_only", "orphan only result", 7))
        .unwrap();

    let _c1 = sm
        .append_entry(SessionEntryKind::Compaction {
            summary: "checkpoint summary".to_string(),
            first_kept_entry_id: u1.clone(),
            tokens_before: 400,
        })
        .unwrap();

    let mut a_removed_ast = mehh_ai::faux_tool_call_message(vec![mehh_ai::faux_tool_call(
        "tc_removed_ast",
        "read",
        serde_json::json!({ "path": "d.rs" }),
    )]);
    a_removed_ast.timestamp = 8;
    let a_removed = sm
        .append_message(Message::Assistant(a_removed_ast))
        .unwrap();
    let _tr_orphaned_by_ast = sm
        .append_message(mk_tool_result("tc_removed_ast", "result orphaned by ast", 9))
        .unwrap();

    let _cm1 = sm
        .append_custom_message(
            "notice",
            UserContent::Text("custom notice".to_string()),
            Some(true),
            None,
        )
        .unwrap();
    let _bs1 = sm
        .append_entry(SessionEntryKind::BranchSummary {
            from_id: "old_leaf".to_string(),
            summary: "branch notes".to_string(),
        })
        .unwrap();

    // Context edits: overwrite u1 twice (latest must win), hide tr_drop, tr_orphan_only, and a_removed.
    sm.append_context_edit(
        &u1,
        Some(ContextEditReplacement {
            content: ContextEditableContent::Text("stale replacement".to_string()),
        }),
    )
    .unwrap();
    sm.append_context_edit(
        &u1,
        Some(ContextEditReplacement {
            content: ContextEditableContent::Text("kept user replaced".to_string()),
        }),
    )
    .unwrap();
    sm.append_context_edit(&tr_drop, None).unwrap();
    sm.append_context_edit(&tr_orphan_only, None).unwrap();
    sm.append_context_edit(&a_removed, None).unwrap();

    let owned_entries: Vec<SessionEntry> = sm.entries().to_vec();
    let ref_entries: Vec<&SessionEntry> = sm.active_path_entries();

    let edits_owned = super::collect_context_edits(&owned_entries);
    let edits_refs = super::collect_context_edits(&ref_entries);
    assert_eq!(edits_owned.len(), edits_refs.len());
    assert_eq!(
        edits_owned.get(u1.as_str()).and_then(|r| r.as_ref()).map(|r| r.content.to_text()),
        Some("kept user replaced".to_string())
    );
    assert_eq!(edits_owned.get(tr_drop.as_str()).copied(), Some(&None));

    let win_owned = super::find_compaction_window(&owned_entries).expect("compaction window");
    let win_refs = super::find_compaction_window(&ref_entries).expect("compaction window refs");
    assert_eq!(win_owned, win_refs);
    let (comp_pos, summary, first_kept_pos) = win_refs;
    assert_eq!(summary, "checkpoint summary");
    assert_eq!(ref_entries[first_kept_pos].id, u1);
    assert!(comp_pos > first_kept_pos);

    let mut removed_result_ids = HashSet::new();
    let mut projected = Vec::new();
    projected.push(Message::System(mehh_ai::SystemMessage {
        content: summary.to_string(),
        timestamp: parse_iso8601_or_now(&ref_entries[comp_pos].timestamp),
    }));
    for &entry in ref_entries[first_kept_pos..comp_pos]
        .iter()
        .chain(ref_entries[comp_pos + 1..].iter())
    {
        if let Some(msg) = super::project_entry_with_edits(entry, &edits_refs, &mut removed_result_ids) {
            projected.push(msg);
        }
    }
    super::clean_orphaned_tool_pairs(&mut projected, &removed_result_ids);

    assert_eq!(projected, sm.build_context_messages());

    // Verify expected surviving messages:
    // 0: System("checkpoint summary")
    // 1: User("kept user replaced")
    // 2: Assistant with only tc_keep (tc_drop_result cleaned)
    // 3: ToolResult(tc_keep)
    // 4: User("custom notice")
    // 5: User(<summary>\nbranch notes\n</summary>)
    assert_eq!(projected.len(), 6);
    assert!(matches!(&projected[0], Message::System(s) if s.content == "checkpoint summary"));
    assert!(matches!(&projected[1], Message::User(u) if u.content.text() == "kept user replaced"));
    match &projected[2] {
        Message::Assistant(a) => {
            let call_ids: Vec<&str> = a
                .content
                .iter()
                .filter_map(|b| match b {
                    mehh_ai::AssistantContentBlock::ToolCall(tc) => Some(tc.id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(call_ids, vec!["tc_keep"]);
        }
        other => panic!("expected assistant message, got {other:?}"),
    }
    assert!(matches!(&projected[3], Message::ToolResult(tr) if tr.tool_call_id == "tc_keep"));
    assert!(matches!(&projected[4], Message::User(u) if u.content.text() == "custom notice"));
    assert!(matches!(
        &projected[5],
        Message::User(u) if u.content.text().contains("<summary>\nbranch notes\n</summary>")
    ));

    // Missing first_kept_entry_id falls back to 0 in find_compaction_window.
    let missing_kept_entries = vec![
        owned_entries[0].clone(),
        SessionEntry {
            id: "c_missing".to_string(),
            parent_id: Some(owned_entries[0].id.clone()),
            timestamp: "2026-11-15T12:00:00.000Z".to_string(),
            kind: SessionEntryKind::Compaction {
                summary: "fallback summary".to_string(),
                first_kept_entry_id: "nonexistent".to_string(),
                tokens_before: 100,
            },
        },
    ];
    assert_eq!(
        super::find_compaction_window(&missing_kept_entries),
        Some((1, "fallback summary", 0))
    );
}

#[test]
fn list_sessions_handles_large_tool_result_subsequent_rename_branch_and_reordered_keys() {
    let dir = crate::TempTestDir::new("list_sessions_r7_edge_cases");
    let sess_dir = dir.path().join("sessions");
    create_dir_all(&sess_dir).unwrap();
    let sess_file = sess_dir.join("r7_session.jsonl");

    let header = SessionHeader {
        kind: "session".to_string(),
        version: 3,
        id: "sess-r7-1".to_string(),
        timestamp: "2026-12-13T00:00:00.000Z".to_string(),
        cwd: dir.path().display().to_string(),
        parent_session: None,
    };
    let u1 = SessionEntry {
        id: "u1".to_string(),
        parent_id: None,
        timestamp: "2026-12-13T00:00:01.000Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("First user prompt for R7".to_string()),
                timestamp: 1,
            }),
        },
    };
    let a1 = SessionEntry {
        id: "a1".to_string(),
        parent_id: Some("u1".to_string()),
        timestamp: "2026-12-13T00:00:02.000Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::Assistant(mehh_ai::faux_tool_call_message(vec![
                mehh_ai::faux_tool_call("c1", "read", serde_json::json!({ "path": "big.log" })),
            ])),
        },
    };

    // Construct a >100 KiB ToolResult line where a 3-byte Vietnamese UTF-8 char ('\u{1ec7}')
    // straddles byte offset 512 so naive `&trimmed[..512]` slicing would panic.
    let probe = SessionEntry {
        id: "tr1".to_string(),
        parent_id: Some("a1".to_string()),
        timestamp: "2026-12-13T00:00:03.000Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::ToolResult(mehh_ai::ToolResultMessage {
                tool_call_id: "c1".to_string(),
                tool_name: "read".to_string(),
                content: vec![mehh_ai::ToolResultContentBlock::Text(
                    mehh_ai::TextContent {
                        text: "__MARKER__".to_string(),
                        text_signature: None,
                    },
                )],
                details: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
                usage: None,
            }),
        },
    };
    let probe_json = serde_json::to_string(&probe).unwrap();
    let marker_pos = probe_json.find("__MARKER__").unwrap();
    assert!(marker_pos < 511, "test marker must sit before byte 512");
    let pad_to_511 = "a".repeat(511 - marker_pos);
    let big_viet = "Ti\u{1ebf}ng Vi\u{1ec7}t d\u{1eef} li\u{1ec7}u l\u{1edb}n ".repeat(4500);
    let tr_text = format!("{pad_to_511}\u{1ec7}{big_viet}");
    let tr1 = SessionEntry {
        id: "tr1".to_string(),
        parent_id: Some("a1".to_string()),
        timestamp: "2026-12-13T00:00:03.000Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::ToolResult(mehh_ai::ToolResultMessage {
                tool_call_id: "c1".to_string(),
                tool_name: "read".to_string(),
                content: vec![mehh_ai::ToolResultContentBlock::Text(
                    mehh_ai::TextContent {
                        text: tr_text,
                        text_signature: None,
                    },
                )],
                details: None,
                is_error: false,
                timestamp: 3,
                duration_ms: None,
                usage: None,
            }),
        },
    };
    let tr1_line = serde_json::to_string(&tr1).unwrap();
    assert!(tr1_line.len() > 100 * 1024);
    assert!(
        !tr1_line.is_char_boundary(512),
        "byte 512 must straddle multi-byte UTF-8 character"
    );

    // Branch A rename (not selected by trailing PersistedBranchSelection)
    let info_a = SessionEntry {
        id: "info_a".to_string(),
        parent_id: Some("tr1".to_string()),
        timestamp: "2026-12-13T00:00:04.000Z".to_string(),
        kind: SessionEntryKind::SessionInfo {
            name: Some("Old Branch Name".to_string()),
        },
    };
    // Branch B rename appearing after the >100 KiB ToolResult line
    let info_y = SessionEntry {
        id: "y".to_string(),
        parent_id: Some("tr1".to_string()),
        timestamp: "2026-12-13T00:00:05.000Z".to_string(),
        kind: SessionEntryKind::SessionInfo {
            name: Some("Renamed After Big Tool".to_string()),
        },
    };
    let info_y_line = serde_json::to_string(&info_y).unwrap();

    // Reordered-key entry > 4096 bytes so keys ("type","id","parentId") sit beyond prefix 512
    let reordered_x_line = format!(
        r#"{{"message":{{"role":"user","content":"{}","timestamp":6}},"timestamp":"2026-12-13T00:00:06.000Z","type":"message","id":"x","parentId":"y"}}"#,
        "r".repeat(4500)
    );
    // Later entry on Branch A (>4096 bytes) that would win if trailing PersistedBranchSelection were ignored
    let later_branch_a = SessionEntry {
        id: "leaf_a".to_string(),
        parent_id: Some("info_a".to_string()),
        timestamp: "2026-12-13T00:00:07.000Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("a".repeat(4500)),
                timestamp: 7,
            }),
        },
    };
    let branch_sel_line = serde_json::to_string(&PersistedBranchSelection::new("x")).unwrap();
    let corrupt_trailing = r#"{"id":"trunc","parentId":"x","timestamp":"2026-12-13T00:00:08.000Z","type":"message","message":"#;

    // Verify fast prefix scanner invariants directly
    assert_eq!(
        super::storage::parse_fast_session_prefix(&tr1_line),
        Some(("tr1", Some("a1")))
    );
    assert_eq!(
        super::storage::parse_fast_session_prefix(&info_y_line),
        None,
        "session_info must fall back to FastSessionLine"
    );
    assert_eq!(
        super::storage::parse_fast_session_prefix(&reordered_x_line),
        None,
        "reordered JSON keys beyond 512B prefix must fall back to FastSessionLine"
    );
    let escaped_id_line = format!(
        r#"{{"id":"esc\\id","parentId":"x","timestamp":"2026-12-13T00:00:08.000Z","type":"message","pad":"{}"}}"#,
        "p".repeat(4500)
    );
    assert_eq!(
        super::storage::parse_fast_session_prefix(&escaped_id_line),
        None,
        "escaped backslash in id must fall back to FastSessionLine"
    );
    let short_line = serde_json::to_string(&a1).unwrap();
    assert!(short_line.len() <= 4096);
    assert_eq!(
        super::storage::parse_fast_session_prefix(&short_line),
        None,
        "lines <= 4096 bytes must bypass fast prefix scanner"
    );

    let contents = [
        serde_json::to_string(&header).unwrap(),
        serde_json::to_string(&u1).unwrap(),
        serde_json::to_string(&a1).unwrap(),
        tr1_line,
        serde_json::to_string(&info_a).unwrap(),
        info_y_line,
        reordered_x_line,
        serde_json::to_string(&later_branch_a).unwrap(),
        branch_sel_line,
        corrupt_trailing.to_string(),
    ]
    .join("\n");
    std::fs::write(&sess_file, contents).unwrap();

    let listed = list_sessions_in_dir(&sess_dir).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].entry_count, 7);
    assert_eq!(listed[0].name.as_deref(), Some("Renamed After Big Tool"));
    assert_eq!(
        listed[0].first_prompt.as_deref(),
        Some("First user prompt for R7")
    );

    // Also verify short malformed `{...}` lines and >4096 malformed lines without `}` are rejected.
    let malformed_dir = dir.path().join("malformed");
    create_dir_all(&malformed_dir).unwrap();
    let short_malformed = r#"{"id":"bad_short","parentId":null,"type":"message","broken":invalid}"#;
    let long_no_close = format!(
        r#"{{"id":"bad_long","parentId":null,"type":"message","pad":"{}"#,
        "q".repeat(4500)
    );
    let malformed_contents = [
        serde_json::to_string(&header).unwrap(),
        serde_json::to_string(&u1).unwrap(),
        short_malformed.to_string(),
        long_no_close,
    ]
    .join("\n");
    std::fs::write(malformed_dir.join("bad.jsonl"), malformed_contents).unwrap();
    let listed_bad = list_sessions_in_dir(&malformed_dir).unwrap();
    assert_eq!(listed_bad.len(), 1);
    assert_eq!(listed_bad[0].entry_count, 1);
}

#[test]
fn clone_at_leaf_with_unreachable_leaf_does_not_write_empty_file() {
    let dir = crate::TempTestDir::new("clone_lazy_unreachable");
    let mut sm = SessionManager::create_file_in_dir(dir.path(), dir.path()).unwrap();
    // Entries exist but no leaf reaches them (leaf_id stays None), so the
    // derived session has no path to persist.
    sm.entries.push(SessionEntry {
        id: "orphan".to_string(),
        parent_id: None,
        timestamp: "2026-01-01T00:00:00.000Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text("orphan".to_string()),
                timestamp: now_ms(),
            }),
        },
    });
    sm.by_id.insert("orphan".to_string(), 0);

    let cloned = sm.clone_at_leaf().unwrap();
    let cloned_path = cloned.file_path().expect("file-backed clone keeps a derived path");
    assert!(
        !cloned_path.exists(),
        "clone with an empty active path must stay lazy instead of writing a header-only file: {}",
        cloned_path.display()
    );
    assert!(!cloned.header_persisted);
}

#[test]
fn list_sessions_skips_duplicate_ids_and_corrupt_large_lines() {
    let dir = crate::TempTestDir::new("list_dup_corrupt");
    let sess_dir = dir.path().join("sessions");
    create_dir_all(&sess_dir).unwrap();
    let header = SessionHeader {
        kind: "session".to_string(),
        version: 3,
        id: "sess-list-dedup".to_string(),
        timestamp: "2026-01-01T00:00:00.000Z".to_string(),
        cwd: "ws".to_string(),
        parent_session: None,
    };
    let user = |id: &str, parent: Option<&str>, text: &str| SessionEntry {
        id: id.to_string(),
        parent_id: parent.map(str::to_string),
        timestamp: "2026-01-01T00:00:01.000Z".to_string(),
        kind: SessionEntryKind::Message {
            message: Message::User(UserMessage {
                content: UserContent::Text(text.to_string()),
                timestamp: now_ms(),
            }),
        },
    };
    let info = |name: &str| SessionEntry {
        id: "info".to_string(),
        parent_id: Some("u1".to_string()),
        timestamp: "2026-01-01T00:00:02.000Z".to_string(),
        kind: SessionEntryKind::SessionInfo {
            name: Some(name.to_string()),
        },
    };
    let mut dup_u1 = user("u1", Some("info"), "duplicate");
    dup_u1.timestamp = "2026-01-01T00:00:03.000Z".to_string();
    let big = user("big", Some("u2"), &"b".repeat(4500));
    let corrupt_large = format!(
        r#"{{"id":"bad","parentId":"big","timestamp":"2026-01-01T00:00:04.000Z","type":"message","pad":"{}","broken":invalid}}"#,
        "q".repeat(4500)
    );
    assert!(
        super::storage::parse_fast_session_prefix(&corrupt_large).is_none(),
        "a >4KiB line with corrupt JSON in its body must not be accepted by the fast prefix"
    );

    let lines = [
        serde_json::to_string(&header).unwrap(),
        serde_json::to_string(&user("u1", None, "first prompt here")).unwrap(),
        serde_json::to_string(&info("First Name")).unwrap(),
        serde_json::to_string(&user("u2", Some("info"), "second")).unwrap(),
        serde_json::to_string(&big).unwrap(),
        serde_json::to_string(&dup_u1).unwrap(),
        serde_json::to_string(&info("Second Name")).unwrap(),
        corrupt_large,
    ];
    std::fs::write(sess_dir.join("s.jsonl"), lines.join("\n")).unwrap();

    let listed = list_sessions_in_dir(&sess_dir).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].entry_count, 4, "duplicate ids and corrupt lines must not be counted");
    assert_eq!(listed[0].name.as_deref(), Some("First Name"), "the first SessionInfo for an id wins");
    assert_eq!(listed[0].first_prompt.as_deref(), Some("first prompt here"));
}

#[test]
fn branch_summary_replacement_overrides_summary_text() {
    let mut s = SessionManager::in_memory(std::env::temp_dir());
    let branch_id = s
        .append_entry(SessionEntryKind::BranchSummary {
            from_id: "somewhere".to_string(),
            summary: "original summary".to_string(),
        })
        .unwrap();
    s.append_context_edit(
        branch_id,
        Some(ContextEditReplacement {
            content: ContextEditableContent::Text("edited summary".to_string()),
        }),
    )
    .unwrap();

    let texts: Vec<String> = s
        .build_context_messages()
        .iter()
        .map(|m| match m {
            Message::User(u) => u.content.text(),
            _ => String::new(),
        })
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("edited summary")),
        "BranchSummary replacement must override the summary text: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("original summary")),
        "original BranchSummary text must be replaced: {texts:?}"
    );
}

#[test]
fn open_session_checked_enforces_session_dir_and_protected_path_boundaries() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let temp = crate::TempTestDir::new("open_session_checked");
    let fake_home = temp.path().join("home");
    let ws = temp.path().join("ws");
    create_dir_all(&fake_home).unwrap();
    create_dir_all(&ws).unwrap();
    let _home_guard = crate::HomeGuard::enter(&fake_home, &_env_lock);

    // 1. Direct non-symlink .jsonl inside session_dir_for_cwd(&ws) is allowed even under WorkspaceOnly.
    let default_sess_dir = session_dir_for_cwd(&ws).unwrap();
    create_dir_all(&default_sess_dir).unwrap();
    let default_sess_file = default_sess_dir.join("s1.jsonl");
    let _ = SessionManager::open_file(&default_sess_file, &ws).unwrap();
    let ws_policy = mehh_tools::core::context::PathPolicy::WorkspaceOnly(vec![ws.clone()]);
    assert!(
        SessionManager::open_session_checked(&default_sess_file, &ws, None, &ws_policy)
            .is_ok(),
        "direct .jsonl in session_dir_for_cwd must be allowed"
    );

    // 2. Custom active_session_dir (--session-dir) direct .jsonl is allowed.
    let custom_dir = temp.path().join("custom_sessions");
    create_dir_all(&custom_dir).unwrap();
    let custom_file = custom_dir.join("s2.jsonl");
    let _ = SessionManager::open_file(&custom_file, &ws).unwrap();
    assert!(
        SessionManager::open_session_checked(
            &custom_file,
            &ws,
            Some(&custom_dir),
            &ws_policy
        )
        .is_ok(),
        "direct .jsonl in custom active_session_dir must be allowed"
    );

    // 3. Protected file under ~/.mehh/agent/auth.json is ALWAYS rejected even with Unrestricted policy.
    let agent_dir = fake_home.join(".mehh").join("agent");
    create_dir_all(&agent_dir).unwrap();
    let auth_jsonl = agent_dir.join("auth.jsonl");
    let _ = SessionManager::open_file(&auth_jsonl, &ws).unwrap();
    assert!(
        SessionManager::open_session_checked(
            &auth_jsonl,
            &ws,
            Some(&agent_dir),
            &mehh_tools::core::context::PathPolicy::Unrestricted,
        )
        .is_err(),
        "files under ~/.mehh/agent must always be rejected"
    );

    // 4. Protected .env inside workspace is rejected.
    let env_file = ws.join(".env");
    std::fs::write(&env_file, "{\"type\":\"session\",\"version\":3,\"id\":\"x\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\".\"}\n").unwrap();
    assert!(
        SessionManager::open_session_checked(
            &env_file,
            &ws,
            None,
            &mehh_tools::core::context::PathPolicy::Unrestricted,
        )
        .is_err(),
        "protected .env file must fail closed"
    );

    // 5. Symlink inside session_dir pointing to ~/.mehh/agent/auth.json must be rejected.
    #[cfg(unix)]
    let link_res = std::os::unix::fs::symlink(&auth_jsonl, default_sess_dir.join("sneaky.jsonl"));
    #[cfg(windows)]
    let link_res = std::os::windows::fs::symlink_file(&auth_jsonl, default_sess_dir.join("sneaky.jsonl"));
    let linked = match link_res {
        Ok(()) => true,
        Err(e) => {
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix: {e}");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (session symlink auth check): cannot create symlink ({e})");
                false
            }
        }
    };
    if linked {
        assert!(
            SessionManager::open_session_checked(
                &default_sess_dir.join("sneaky.jsonl"),
                &ws,
                None,
                &ws_policy
            )
            .is_err(),
            "symlink inside session_dir pointing to protected file must be rejected"
        );
    }

    // 6. A protected directory passed as active_session_dir must not bypass
    // the protected-component check.
    let ssh_dir = fake_home.join(".ssh");
    create_dir_all(&ssh_dir).unwrap();
    let ssh_file = ssh_dir.join("s3.jsonl");
    let _ = SessionManager::open_file(&ssh_file, &ws).unwrap();
    assert!(
        SessionManager::open_session_checked(
            &ssh_file,
            &ws,
            Some(&ssh_dir),
            &mehh_tools::core::context::PathPolicy::Unrestricted,
        )
        .is_err(),
        "files under a protected active_session_dir must be rejected"
    );
}

#[test]
fn open_session_checked_rejects_symlinked_session_dir_parents() {
    let _env_lock = crate::ENV_MUTEX.blocking_lock();
    let temp = crate::TempTestDir::new("open_session_checked_symlink_dir");
    let fake_home = temp.path().join("home");
    let ws = temp.path().join("ws");
    let outside = temp.path().join("outside");
    let real_active = temp.path().join("real_active");
    create_dir_all(&fake_home).unwrap();
    create_dir_all(&ws).unwrap();
    create_dir_all(&outside).unwrap();
    create_dir_all(&real_active).unwrap();
    let _home_guard = crate::HomeGuard::enter(&fake_home, &_env_lock);

    let ws_policy = mehh_tools::core::context::PathPolicy::WorkspaceOnly(vec![ws.clone()]);
    let outside_sess = outside.join("s1.jsonl");
    let _ = SessionManager::open_file(&outside_sess, &ws).unwrap();
    let real_active_sess = real_active.join("s3.jsonl");
    let _ = SessionManager::open_file(&real_active_sess, &ws).unwrap();

    let default_sess_dir = session_dir_for_cwd(&ws).unwrap();
    create_dir_all(default_sess_dir.parent().unwrap()).unwrap();
    let linked_active = temp.path().join("linked_active");
    let linked_parent = temp.path().join("linked_parent");

    let link_dir = |src: &std::path::Path, dst: &std::path::Path| -> bool {
        #[cfg(unix)]
        let res = std::os::unix::fs::symlink(src, dst);
        #[cfg(windows)]
        let res = std::os::windows::fs::symlink_dir(src, dst);
        match res {
            Ok(()) => true,
            Err(e) => {
                #[cfg(unix)]
                panic!("dir symlink creation must succeed on Unix: {e}");
                #[cfg(not(unix))]
                {
                    eprintln!("SKIPPED (symlinked session dir test): {e}");
                    false
                }
            }
        }
    };

    if link_dir(&outside, &default_sess_dir) {
        assert!(
            SessionManager::open_session_checked(
                &default_sess_dir.join("s1.jsonl"),
                &ws,
                None,
                &ws_policy,
            )
            .is_err(),
            "symlinked default session dir must not satisfy in_default"
        );
        assert!(
            SessionManager::open_session_checked(&outside_sess, &ws, None, &ws_policy).is_err(),
            "target of symlinked default session dir must not satisfy in_default"
        );
    }

    if link_dir(&outside, &linked_active) {
        assert!(
            SessionManager::open_session_checked(
                &linked_active.join("s1.jsonl"),
                &ws,
                Some(&linked_active),
                &ws_policy,
            )
            .is_err(),
            "symlinked active_session_dir must not satisfy in_active"
        );
    }

    if link_dir(&real_active, &linked_parent) {
        assert!(
            SessionManager::open_session_checked(
                &linked_parent.join("s3.jsonl"),
                &ws,
                Some(&real_active),
                &ws_policy,
            )
            .is_err(),
            "symlinked resolved parent must not satisfy in_active"
        );
    }
}

#[test]
fn open_or_create_by_id_matches_header_case_insensitively_and_rejects_duplicates() {
    let dir = crate::TempTestDir::new("open_or_create_by_id");
    let ws = dir.path().join("ws");
    let sess_dir = dir.path().join("sessions");
    create_dir_all(&ws).unwrap();
    create_dir_all(&sess_dir).unwrap();

    // 1. Creates a new file when ID does not exist yet.
    let created = SessionManager::open_or_create_by_id(&sess_dir, &ws, "Alpha-One").unwrap();
    let created_path = created.file_path().unwrap().to_path_buf();
    assert!(created_path.exists());
    assert_eq!(created.session_id(), "Alpha-One");

    // 2. Re-opens existing session case-insensitively without allocating a new file.
    let reopened = SessionManager::open_or_create_by_id(&sess_dir, &ws, "alpha-one").unwrap();
    assert_eq!(reopened.file_path().unwrap(), created_path.as_path());
    assert_eq!(reopened.session_id(), "Alpha-One");

    // 3. BOM + leading blank line header matches cleanly.
    let bom_path = sess_dir.join("bom.jsonl");
    std::fs::write(
        &bom_path,
        "\u{feff}\n{\"type\":\"session\",\"version\":3,\"id\":\"Bom-Id\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/tmp\"}\nnot-json-body-skipped\n",
    )
    .unwrap();
    let bom_opened = SessionManager::open_or_create_by_id(&sess_dir, &ws, "bom-id").unwrap();
    assert_eq!(bom_opened.file_path().unwrap(), bom_path.as_path());

    // 4. Duplicate header IDs (case-insensitive) fail with duplicate error.
    let dup_path = sess_dir.join("dup.jsonl");
    std::fs::write(
        &dup_path,
        "{\"type\":\"session\",\"version\":3,\"id\":\"ALPHA-ONE\",\"timestamp\":\"2026-01-02T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
    )
    .unwrap();
    let dup_err = SessionManager::open_or_create_by_id(&sess_dir, &ws, "alpha-one")
        .err()
        .expect("duplicate ID must fail");
    assert!(
        dup_err.to_string().contains("Duplicate session ID"),
        "unexpected duplicate error: {dup_err}"
    );
}

#[test]
fn audit_list_and_latest_session_skip_symlink_entries_and_clone_lazy_empty() {
    let dir = crate::TempTestDir::new("sess_symlink_lazy");
    let sess_dir = dir.path().join("sessions");
    let outside_dir = dir.path().join("outside");
    std::fs::create_dir_all(&sess_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();

    let outside_file = outside_dir.join("secret.jsonl");
    std::fs::write(
        &outside_file,
        "{\"type\":\"session\",\"version\":3,\"id\":\"secret-id\",\"timestamp\":\"2099-01-01T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
    )
    .unwrap();

    let real_file = sess_dir.join("real.jsonl");
    std::fs::write(
        &real_file,
        "{\"type\":\"session\",\"version\":3,\"id\":\"real-id\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/tmp\"}\n",
    )
    .unwrap();

    let link_file = sess_dir.join("leak.jsonl");
    #[cfg(unix)]
    let link_res = std::os::unix::fs::symlink(&outside_file, &link_file);
    #[cfg(windows)]
    let link_res = std::os::windows::fs::symlink_file(&outside_file, &link_file);
    let linked = match link_res {
        Ok(()) => true,
        Err(e) => {
            #[cfg(unix)]
            panic!("symlink creation must succeed on Unix: {e}");
            #[cfg(not(unix))]
            {
                eprintln!("SKIPPED (audit_list_and_latest_session_skip_symlink_entries): cannot create symlink ({e})");
                false
            }
        }
    };
    if linked {
        let listed = list_sessions_in_dir(&sess_dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "real-id");
        let latest = latest_session_path_in_dir(&sess_dir).unwrap().unwrap();
        assert_eq!(latest.file_name().and_then(|n| n.to_str()), Some("real.jsonl"));
    }

    let lazy = SessionManager::create_file_in_dir(dir.path(), &sess_dir).unwrap();
    assert!(!lazy.header_persisted);
    let cloned = lazy.clone_at_leaf().unwrap();
    assert!(
        !cloned.header_persisted,
        "cloning an unpersisted empty lazy session must stay unpersisted"
    );
    if let Some(p) = cloned.file_path() {
        assert!(!p.exists(), "cloning empty lazy session must not create file");
    }
}

#[test]
fn new_session_defers_file_creation_until_first_persisted_entry() {
    let dir = crate::TempTestDir::new("sess_lazy_new");
    let ws = dir.path().join("ws");
    let sess_dir = dir.path().join("sessions");
    create_dir_all(&ws).unwrap();
    create_dir_all(&sess_dir).unwrap();

    let mut sm = SessionManager::create_file_in_dir(&sess_dir, &ws).unwrap();
    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("first session msg".to_string()),
        timestamp: 100,
    }))
    .unwrap();
    assert_eq!(list_sessions_in_dir(&sess_dir).unwrap().len(), 1);

    let first_id = sm.session_id().to_string();
    sm.new_session().unwrap();
    assert_ne!(sm.session_id(), first_id);
    let lazy_path = sm.file_path().expect("file_path set").to_path_buf();
    assert!(!sm.header_persisted);
    assert!(
        !lazy_path.exists(),
        "new_session must not create empty file on disk before first persisted entry: {}",
        lazy_path.display()
    );
    assert_eq!(list_sessions_in_dir(&sess_dir).unwrap().len(), 1);

    sm.append_message(Message::User(UserMessage {
        content: UserContent::Text("persisted second msg".to_string()),
        timestamp: 200,
    }))
    .unwrap();
    assert!(sm.header_persisted);
    assert!(lazy_path.exists());
    let reopened = SessionManager::open_file(&lazy_path, &ws).unwrap();
    assert_eq!(reopened.entries().len(), 1);
    assert_eq!(list_sessions_in_dir(&sess_dir).unwrap().len(), 2);
}
