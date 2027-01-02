use std::path::PathBuf;
use std::sync::Arc;
use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use crate::core::context::{self, PathPolicy};
use crate::core::fs::{
    atomic_write_checked, create_parent_dirs_with_rollback, read_file_bounded, run_rollback,
};
use crate::file_mutation_queue::with_file_mutation_queue_key;
use crate::undo_edit::{EditUndoStore, MAX_TOTAL_UNDO_BYTES, UNDO_UNAVAILABLE_WARNING};

const MAX_WRITE_FILE_BYTES: usize = 50 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct WriteTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub undo_store: Option<Arc<EditUndoStore>>,
    pub sandbox_config: Option<crate::SharedSandboxConfig>,
}

impl WriteTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            path_policy: PathPolicy::Unrestricted,
            undo_store: None,
            sandbox_config: None,
        }
    }

    pub fn with_undo_store(mut self, undo_store: Arc<EditUndoStore>) -> Self {
        self.undo_store = Some(undo_store);
        self
    }

    pub fn with_path_policy(mut self, policy: PathPolicy) -> Self {
        self.path_policy = policy;
        self
    }

    pub fn with_sandbox_config(mut self, sandbox_config: crate::SharedSandboxConfig) -> Self {
        self.sandbox_config = Some(sandbox_config);
        self
    }
}

#[async_trait]
impl AgentTool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to write (relative or absolute)"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file"
                }
            },
            "required": ["path", "content"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(false)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        mut params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }

        let path_str = params
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'path'".to_string())?
            .to_string();

        let content_len = params
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'content'".to_string())?
            .len();
        if content_len > MAX_WRITE_FILE_BYTES {
            return Err(format!(
                "Content for {} is too large to write ({} bytes exceeds {} byte limit)",
                path_str, content_len, MAX_WRITE_FILE_BYTES
            ));
        }
        let content = match params.remove("content") {
            Some(serde_json::Value::String(s)) => s,
            _ => return Err("Missing required parameter 'content'".to_string()),
        };

        let effective_policy = context::effective_write_path_policy(
            &self.cwd,
            &self.path_policy,
            self.sandbox_config.as_ref(),
        )?;
        let full_path = context::resolve_path(&self.cwd, &effective_policy, &path_str)?;
        // Bound to the path the security inspector approved, not to whatever
        // the path happens to resolve to now.
        let inspected_target = crate::core::fs::inspected_target(&params, &full_path).await;
        // The requested path passed policy, but a dangling symlink can resolve
        // to a target outside the allowed roots. Validate the target itself.
        effective_policy.validate(&inspected_target)?;
        let undo_store = self.undo_store.clone();
        let cancel_inner = cancel.clone();
        let queue_target = inspected_target.clone();

        with_file_mutation_queue_key(&queue_target, |queue_key| async move {
            if cancel_inner.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }

            let current_target = crate::core::fs::resolve_write_target_checked(&full_path).await?;
            if !crate::core::fs::targets_match(&current_target, &inspected_target) {
                return Err(format!(
                    "Refusing to write {}: target changed since it was inspected",
                    path_str
                ));
            }

            let existing_info = match tokio::fs::metadata(&full_path).await {
                Ok(meta) => {
                    if meta.is_dir() {
                        return Err(format!("Path is a directory: {}", path_str));
                    }
                    if !meta.file_type().is_file() {
                        return Err(format!("Path is not a regular file: {}", path_str));
                    }
                    Some((meta.len(), meta.permissions()))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(format!("Failed to stat {}: {}", path_str, e)),
            };

            let mut rollback_log = Vec::new();
            if let Err(err) = create_parent_dirs_with_rollback(&current_target, &mut rollback_log).await {
                if let Some(rb_err) = run_rollback(rollback_log).await {
                    return Err(format!("{err}; rollback also failed: {rb_err}"));
                }
                return Err(err);
            }

            if cancel_inner.is_cancelled() {
                let _ = run_rollback(rollback_log).await;
                return Err("Tool execution cancelled".to_string());
            }

            // Snapshot must be captured before the replacement, but only
            // recorded after the atomic write succeeds. Reuse initial stat so
            // huge files are not read into RAM just to be rejected by push_transaction.
            let mut undo_unavailable = false;
            let pre_bytes: Option<Option<Vec<u8>>> = if undo_store.is_some() {
                match existing_info {
                    Some((len, _)) if len > crate::undo_edit::MAX_SNAPSHOT_BYTES as u64 => {
                        undo_unavailable = true;
                        None
                    }
                    Some(_) => match read_file_bounded(&full_path, crate::undo_edit::MAX_SNAPSHOT_BYTES as u64).await {
                        Ok(Some(bytes)) => Some(Some(bytes)),
                        Ok(None) => {
                            undo_unavailable = true;
                            None
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
                        Err(e) => {
                            let _ = run_rollback(rollback_log).await;
                            return Err(format!(
                                "Failed to read {} for undo snapshot: {}",
                                path_str, e
                            ));
                        }
                    },
                    None => Some(None),
                }
            } else {
                None
            };

            let path_for_err = path_str.clone();
            let (content, pre_bytes, post_hash, byte_count, line_count) =
                tokio::task::spawn_blocking(move || {
                    let orig_text = pre_bytes
                        .as_ref()
                        .and_then(|opt| opt.as_deref())
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .unwrap_or("");
                    if crate::core::text::looks_like_echoed_anchors(&content, orig_text) {
                        return Err(format!(
                            "Refusing to write {path_for_err}: content appears to contain echoed ReadTool line-number anchors (N#xx|). Strip those prefixes before writing."
                        ));
                    }
                    let hash = mehh_ai::sha256_bytes(content.as_bytes());
                    let bytes = content.len();
                    let lines = content.lines().count();
                    Ok((content, pre_bytes, hash, bytes, lines))
                })
                .await
                .map_err(|e| format!("Write validation task failed: {e}"))??;

            if let Err(err) =
                atomic_write_checked(&full_path, &inspected_target, content.as_bytes()).await
            {
                if let Some(rb_err) = run_rollback(rollback_log).await {
                    return Err(format!("{err}; rollback also failed: {rb_err}"));
                }
                return Err(err);
            }
            crate::core::index::invalidate_workspace_index_for_path(&inspected_target);

            let existing_permissions = existing_info.map(|(_, p)| p);
            if let Some(store) = undo_store.as_ref() {
                if let Some(pre) = pre_bytes {
                    if !store.push_single_file_tx_with_permissions(
                        queue_key.clone(),
                        full_path.clone(),
                        inspected_target.clone(),
                        pre,
                        post_hash,
                        format!("write {path_str}"),
                        existing_permissions,
                    ) {
                        undo_unavailable = true;
                    }
                }
                if undo_unavailable {
                    store.invalidate_file_with_key(&queue_key);
                }
            }
            let warning = if undo_unavailable {
                format!("\n\n{}", UNDO_UNAVAILABLE_WARNING)
            } else if undo_store.is_some() && byte_count > MAX_TOTAL_UNDO_BYTES {
                "\n\nNote: written file exceeds the 16 MiB undo drift-check limit; undo_edit will require force=true.".to_string()
            } else {
                String::new()
            };

            Ok(AgentToolResult::text(format!(
                "Successfully wrote {} bytes ({} lines) to {}{}",
                byte_count, line_count, path_str, warning
            )))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_refuses_target_mismatch_before_creating_parent_dirs() {
        let dir = crate::TempTestDir::new("write_target_mismatch");
        let missing_parent = dir.path().join("nested_missing");
        let file = missing_parent.join("file.txt");
        let other = dir.path().join("other.txt");

        let tool = WriteTool::new(dir.path().to_path_buf());
        let mut params = serde_json::Map::new();
        params.insert("path".into(), json!("nested_missing/file.txt"));
        params.insert("content".into(), json!("data"));
        params.insert(
            mehh_agent::INSPECTED_TARGET_ARG.into(),
            json!(other.to_string_lossy()),
        );

        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("changed since it was inspected"), "got: {err}");
        assert!(
            !missing_parent.exists(),
            "parent directory must not be created when target mismatches"
        );
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn write_over_large_file_skips_snapshot_and_warns_undo_unavailable() {
        let dir = crate::TempTestDir::new("write_oversized_stat");
        let file = dir.path().join("huge.bin");
        {
            let f = std::fs::File::create(&file).unwrap();
            f.set_len(crate::undo_edit::MAX_SNAPSHOT_BYTES as u64 + 1024)
                .unwrap();
        }

        let store = Arc::new(EditUndoStore::new());
        let tool = WriteTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
        let params = json!({ "path": "huge.bin", "content": "small" })
            .as_object()
            .unwrap()
            .clone();

        let res = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text.contains("undo is unavailable"), "got: {text}");
        assert!(!store.has_snapshot(&file));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "small");
    }

    #[tokio::test]
    async fn write_small_then_oversized_then_overwrite_invalidates_stale_snapshot() {
        let dir = crate::TempTestDir::new("write_c15_stale_snapshot");
        let file = dir.path().join("f.txt");
        let store = Arc::new(EditUndoStore::new());
        let write_tool = WriteTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());

        let p1 = json!({ "path": "f.txt", "content": "small" })
            .as_object()
            .unwrap()
            .clone();
        write_tool
            .execute("tc1", p1, CancellationToken::new(), None)
            .await
            .unwrap();

        let huge = "x".repeat(crate::undo_edit::MAX_SNAPSHOT_BYTES + 128);
        let p2 = json!({ "path": "f.txt", "content": huge })
            .as_object()
            .unwrap()
            .clone();
        write_tool
            .execute("tc2", p2, CancellationToken::new(), None)
            .await
            .unwrap();

        let p3 = json!({ "path": "f.txt", "content": "after" })
            .as_object()
            .unwrap()
            .clone();
        let res3 = write_tool
            .execute("tc3", p3, CancellationToken::new(), None)
            .await
            .unwrap();
        let text3 = match &res3.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(text3.contains("undo is unavailable"), "got: {text3}");

        let undo = crate::UndoEditTool::new(dir.path().to_path_buf(), store);
        let up = json!({ "path": "f.txt" }).as_object().unwrap().clone();
        let err = undo
            .execute("tc_undo", up, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.to_lowercase().contains("unavailable"), "got: {err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");
    }

    #[tokio::test]
    async fn write_rejects_existing_directory_upfront() {
        let dir = crate::TempTestDir::new("write_dir_reject");
        let sub = dir.path().join("subdir");
        std::fs::create_dir_all(&sub).unwrap();

        let store = Arc::new(EditUndoStore::new());
        let tool = WriteTool::new(dir.path().to_path_buf()).with_undo_store(store);
        let params = json!({ "path": "subdir", "content": "data" })
            .as_object()
            .unwrap()
            .clone();
        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("Path is a directory"), "got: {err}");
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["subdir".to_string()]);
    }

    #[tokio::test]
    async fn write_creates_dangling_symlink_target_parent() {
        let dir = crate::TempTestDir::new("write_dangling_parent");
        let missing_dir = dir.path().join("missing_sub");
        let target = missing_dir.join("target.txt");
        let link = dir.path().join("link.txt");
        #[cfg(unix)]
        let sym = std::os::unix::fs::symlink(&target, &link);
        #[cfg(windows)]
        let sym = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(not(any(unix, windows)))]
        let sym: std::io::Result<()> = Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "u"));
        match sym {
            Ok(()) => {
                let tool = WriteTool::new(dir.path().to_path_buf());
                let params = json!({ "path": "link.txt", "content": "hello" })
                    .as_object()
                    .unwrap()
                    .clone();
                tool.execute("tc", params, CancellationToken::new(), None)
                    .await
                    .expect("write through dangling symlink should create target parent");
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello");
            }
            Err(e) => {
                #[cfg(unix)]
                panic!("symlink creation must succeed on Unix: {e}");
                #[cfg(not(unix))]
                eprintln!("SKIPPED (write_creates_dangling_symlink_target_parent): {e}");
            }
        }
    }

    #[tokio::test]
    async fn write_rollback_removes_created_parent_dirs_when_aborted() {
        let dir = crate::TempTestDir::new("write_parent_rollback");
        let nested_file = dir.path().join("a").join("b").join("c.txt");
        let mut rollback_log = Vec::new();
        create_parent_dirs_with_rollback(&nested_file, &mut rollback_log)
            .await
            .unwrap();
        assert!(dir.path().join("a").join("b").is_dir());
        assert!(run_rollback(rollback_log).await.is_none());
        assert!(!dir.path().join("a").exists());
        assert!(dir.path().is_dir());
    }

    #[tokio::test]
    async fn write_owned_buffer_preserves_undo_and_rejects_echoed_anchors() {
        let dir = crate::TempTestDir::new("write_owned_undo");
        let file = dir.path().join("sample.txt");
        let orig = "alpha\nbeta\ngamma\n";
        std::fs::write(&file, orig).unwrap();

        let store = Arc::new(EditUndoStore::new());
        let write_tool = WriteTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());

        let anchored = "1#aa|alpha\n2#bb|beta\n3#cc|gamma\n4#dd|delta\n";
        let bad = json!({ "path": "sample.txt", "content": anchored })
            .as_object()
            .unwrap()
            .clone();
        let err = write_tool
            .execute("tc_bad", bad, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("echoed ReadTool line-number anchors"), "got: {err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), orig);

        let updated = "one\ntwo\n";
        let good = json!({ "path": "sample.txt", "content": updated })
            .as_object()
            .unwrap()
            .clone();
        let res = write_tool
            .execute("tc_good", good, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("8 bytes (2 lines)"), "got: {txt}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), updated);

        let undo = crate::UndoEditTool::new(dir.path().to_path_buf(), store);
        let up = json!({ "path": "sample.txt" }).as_object().unwrap().clone();
        undo.execute("tc_undo", up, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), orig);
    }
}
