use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use mehh_ai::{TextContent, ToolResultContentBlock};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::core::context::{self, PathPolicy};
use crate::core::fs::{atomic_write_checked, read_file_bounded, MAX_DIFF_INPUT_BYTES};
use crate::core::output::truncate_head;
use crate::core::text::{
    apply_replacements_to_original, closest_line_hint, normalize_crlf_cow, split_bom,
    MatchedReplacement,
};
pub use crate::core::text::normalize_for_fuzzy_match;
use crate::undo_edit::{EditUndoStore, UNDO_UNAVAILABLE_WARNING};

const MAX_DIFF_BYTES: usize = 64 * 1024;
const MAX_EDIT_FILE_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct EditTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub undo_store: Option<Arc<EditUndoStore>>,
    pub sandbox_config: Option<crate::SharedSandboxConfig>,
}

impl EditTool {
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

#[derive(Debug, Clone)]
struct SingleEdit {
    old_text: String,
    new_text: String,
}

#[derive(Debug, Clone)]
struct MatchedEdit {
    index: usize,
    span: MatchedReplacement,
}

fn required_string<'a>(
    value: &'a serde_json::Value,
    aliases: &[&str],
    label: &str,
) -> Result<&'a str, String> {
    aliases
        .iter()
        .find_map(|key| {
            value
                .get(*key)
                .filter(|v| !v.is_null())
                .and_then(|v| v.as_str())
        })
        .ok_or_else(|| format!("{label} must be a string"))
}

fn optional_string_alias<'a>(
    value: &'a serde_json::Map<String, serde_json::Value>,
    aliases: &[&str],
    label: &str,
) -> Result<Option<&'a str>, String> {
    for key in aliases {
        if let Some(v) = value.get(*key).filter(|v| !v.is_null()) {
            let s = v
                .as_str()
                .ok_or_else(|| format!("{label} must be a string"))?;
            return Ok(Some(s));
        }
    }
    Ok(None)
}

fn parse_edits(params: &serde_json::Map<String, serde_json::Value>) -> Result<Vec<SingleEdit>, String> {
    let mut edits = Vec::new();

    if let Some(edits_val) = params.get("edits").filter(|v| !v.is_null()) {
        let owned_items: Vec<serde_json::Value>;
        let items: &[serde_json::Value] = if let Some(arr) = edits_val.as_array() {
            arr.as_slice()
        } else if let Some(s) = edits_val.as_str() {
            owned_items = serde_json::from_str(s)
                .map_err(|e| format!("Failed to parse 'edits' JSON string: {e}"))?;
            &owned_items
        } else {
            return Err("Parameter 'edits' must be an array or a JSON string".to_string());
        };

        for (i, item) in items.iter().enumerate() {
            if !item.is_object() {
                return Err(format!("edits[{i}] must be an object"));
            }
            let old_text = required_string(
                item,
                &["oldText", "old_text", "old_string"],
                &format!("edits[{i}].oldText"),
            )?;
            let new_text = required_string(
                item,
                &["newText", "new_text", "new_string"],
                &format!("edits[{i}].newText"),
            )?;
            edits.push(SingleEdit {
                old_text: old_text.to_string(),
                new_text: new_text.to_string(),
            });
        }
    }

    let old = optional_string_alias(params, &["oldText", "old_text", "old_string"], "oldText")?;
    let new = optional_string_alias(params, &["newText", "new_text", "new_string"], "newText")?;

    if !edits.is_empty() {
        if old.is_some() || new.is_some() {
            return Err(
                "Cannot combine non-empty 'edits' array with top-level 'oldText'/'newText'"
                    .to_string(),
            );
        }
    } else if let (Some(old), Some(new)) = (old, new) {
        edits.push(SingleEdit {
            old_text: old.to_string(),
            new_text: new.to_string(),
        });
    } else if old.is_some() || new.is_some() {
        return Err("Both 'oldText' and 'newText' are required for a single edit".to_string());
    }

    if edits.is_empty() {
        return Err("Edit tool requires either 'edits' array or 'oldText' and 'newText' parameters.".to_string());
    }

    for (i, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(format!("edits[{}].oldText must not be empty.", i));
        }
    }

    Ok(edits)
}

use crate::file_mutation_queue::with_file_mutation_queue_key;

struct LineSpan<'a> {
    start: usize,
    end_excl_nl: usize,
    end_incl_nl: usize,
    has_nl: bool,
    text: &'a str,
}

fn split_lines_with_offsets(s: &str) -> Vec<LineSpan<'_>> {
    let mut lines = Vec::new();
    let mut offset = 0usize;
    for part in s.split_inclusive('\n') {
        let end_incl_nl = offset + part.len();
        let (has_nl, text) = match part.strip_suffix('\n') {
            Some(stripped) => (true, stripped),
            None => (false, part),
        };
        let end_excl_nl = offset + text.len();
        lines.push(LineSpan {
            start: offset,
            end_excl_nl,
            end_incl_nl,
            has_nl,
            text,
        });
        offset = end_incl_nl;
    }
    lines
}

fn find_fuzzy_matches(content: &str, old_norm: &str) -> Vec<(usize, usize)> {
    let had_trailing_nl = old_norm.ends_with('\n');
    let pat_body = if had_trailing_nl {
        &old_norm[..old_norm.len() - 1]
    } else {
        old_norm
    };
    let pat_lines: Vec<&str> = pat_body
        .split('\n')
        .map(|l| l.trim_end_matches([' ', '\t']))
        .collect();
    let content_lines = split_lines_with_offsets(content);

    let mut matches = Vec::new();
    if pat_lines.is_empty() {
        return matches;
    }

    if pat_lines.len() == 1 && !had_trailing_nl {
        let pat = pat_lines[0];
        if pat.is_empty() {
            return matches;
        }
        let pat_trimmed_ws = pat.len() < pat_body.len();
        for span in &content_lines {
            let trimmed = span.text.trim_end_matches([' ', '\t']);
            for (rel_idx, _) in trimmed.match_indices(pat) {
                if pat_trimmed_ws && rel_idx + pat.len() != trimmed.len() {
                    continue;
                }
                let abs_start = span.start + rel_idx;
                let abs_end = if rel_idx + pat.len() == trimmed.len() {
                    // Consume trailing whitespace on that line when matching up to line end
                    span.end_excl_nl
                } else {
                    abs_start + pat.len()
                };
                matches.push((abs_start, abs_end));
            }
        }
        return matches;
    }

    if pat_lines.len() > content_lines.len() {
        return matches;
    }

    for r in 0..=content_lines.len() - pat_lines.len() {
        let last_span = &content_lines[r + pat_lines.len() - 1];
        if had_trailing_nl && !last_span.has_nl {
            continue;
        }
        let all_match = pat_lines.iter().enumerate().all(|(k, pat_line)| {
            let trimmed = content_lines[r + k].text.trim_end_matches([' ', '\t']);
            trimmed == *pat_line
        });
        if all_match {
            let start = content_lines[r].start;
            let end = if had_trailing_nl {
                last_span.end_incl_nl
            } else {
                last_span.end_excl_nl
            };
            matches.push((start, end));
        }
    }
    matches
}

#[async_trait]
impl AgentTool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Edit a file by replacing exact text (with trailing-whitespace fuzzy fallback). Every edits[].oldText must match a unique, non-overlapping region of the file."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to edit (relative or absolute)"
                },
                "oldText": {
                    "type": "string",
                    "description": "Exact text to replace (for single edit)"
                },
                "newText": {
                    "type": "string",
                    "description": "Replacement text (for single edit)"
                },
                "edits": {
                    "type": "array",
                    "description": "List of targeted replacements",
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": {
                                "type": "string",
                                "description": "Exact text to replace"
                            },
                            "newText": {
                                "type": "string",
                                "description": "Replacement text"
                            }
                        },
                        "required": ["oldText", "newText"]
                    }
                }
            },
            "required": ["path"]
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
        params: serde_json::Map<String, serde_json::Value>,
        cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }

        let path_str = params
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'path'".to_string())?;

        let edits = parse_edits(&params)?;

        let effective_policy = context::effective_write_path_policy(
            &self.cwd,
            &self.path_policy,
            self.sandbox_config.as_ref(),
        )?;
        let full_path = context::resolve_path(&self.cwd, &effective_policy, path_str)?;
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
            // The queue await may have been waiting while the caller cancelled.
            if cancel_inner.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            let current_target = crate::core::fs::resolve_write_target_checked(&full_path).await?;
            if !crate::core::fs::targets_match(&current_target, &inspected_target) {
                return Err(format!(
                    "Refusing to edit {}: target changed since it was inspected",
                    path_str
                ));
            }
            let meta = match tokio::fs::metadata(&full_path).await {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(format!("File not found: {}", path_str));
                }
                Err(e) => return Err(format!("Failed to stat {}: {}", path_str, e)),
            };
            if meta.is_dir() {
                return Err(format!("Path is a directory: {}", path_str));
            }
            if !meta.file_type().is_file() {
                return Err(format!("Path is not a regular file: {}", path_str));
            }
            if meta.len() > MAX_EDIT_FILE_BYTES {
                return Err(format!(
                    "File {} is too large to edit ({} bytes exceeds {} byte limit)",
                    path_str,
                    meta.len(),
                    MAX_EDIT_FILE_BYTES
                ));
            }

            let raw_bytes = match read_file_bounded(&full_path, MAX_EDIT_FILE_BYTES)
                .await
                .map_err(|e| format!("Failed to read {}: {}", path_str, e))?
            {
                Some(b) => b,
                None => {
                    return Err(format!(
                        "File {} is too large to edit (exceeds {} byte limit)",
                        path_str, MAX_EDIT_FILE_BYTES
                    ));
                }
            };

            let undo_bytes = if undo_store.is_some()
                && raw_bytes.len() <= crate::undo_edit::MAX_SNAPSHOT_BYTES
            {
                Some(raw_bytes.clone())
            } else {
                None
            };

            let raw_content = String::from_utf8(raw_bytes)
                .map_err(|e| format!("File {} is not valid UTF-8: {}", path_str, e))?;

            let (bom, content) = split_bom(&raw_content);
            let normalized_content = normalize_crlf_cow(content);
            let content_is_lf = matches!(normalized_content, Cow::Borrowed(_));

            let mut matched_edits: Vec<MatchedEdit> = Vec::with_capacity(edits.len());

            for (i, edit) in edits.iter().enumerate() {
                let old_norm = normalize_crlf_cow(&edit.old_text);
                let new_norm = normalize_crlf_cow(&edit.new_text).into_owned();

                let mut exact_count = 0usize;
                let mut first_exact = (0usize, 0usize);
                for (m_start, _) in normalized_content.match_indices(old_norm.as_ref()) {
                    if exact_count == 0 {
                        first_exact = (m_start, m_start + old_norm.len());
                    }
                    exact_count += 1;
                }

                let (start, end) = if exact_count == 1 {
                    first_exact
                } else if exact_count > 1 {
                    return Err(format!(
                        "Found {} occurrences of edits[{}] in {}. Each oldText must be unique. Please provide more context to make it unique.",
                        exact_count, i, path_str
                    ));
                } else {
                    let fuzzy_matches = find_fuzzy_matches(&normalized_content, &old_norm);
                    if fuzzy_matches.len() == 1 {
                        fuzzy_matches[0]
                    } else if fuzzy_matches.len() > 1 {
                        return Err(format!(
                            "Found {} fuzzy matches for edits[{}] in {}. Each oldText must be unique. Please provide more context to make it unique.",
                            fuzzy_matches.len(), i, path_str
                        ));
                    } else {
                        let hint = closest_line_hint(&normalized_content, &old_norm)
                            .map(|h| format!("\n{h}"))
                            .unwrap_or_default();
                        return Err(format!(
                            "Could not find edits[{}] in {}. The oldText must match exact or trailing-whitespace-normalized text.{hint}",
                            i, path_str
                        ));
                    }
                };

                matched_edits.push(MatchedEdit {
                    index: i,
                    span: MatchedReplacement {
                        start,
                        end,
                        new_text: new_norm,
                    },
                });
            }

            matched_edits.sort_by_key(|m| m.span.start);
            for i in 1..matched_edits.len() {
                let prev = &matched_edits[i - 1];
                let curr = &matched_edits[i];
                if prev.span.end > curr.span.start {
                    return Err(format!(
                        "edits[{}] and edits[{}] overlap in {}. Merge them into one edit or target disjoint regions.",
                        prev.index, curr.index, path_str
                    ));
                }
            }

            let replacements: Vec<MatchedReplacement> =
                matched_edits.into_iter().map(|m| m.span).collect();

            if replacements
                .iter()
                .all(|m| &normalized_content[m.start..m.end] == m.new_text.as_str())
            {
                return Err(format!(
                    "No changes made to {}. Replacement produced identical content.",
                    path_str
                ));
            }

            let final_body = if content_is_lf {
                let mut new_normalized = String::with_capacity(normalized_content.len());
                let mut last_idx = 0;
                for m in &replacements {
                    new_normalized.push_str(&normalized_content[last_idx..m.start]);
                    new_normalized.push_str(&m.new_text);
                    last_idx = m.end;
                }
                new_normalized.push_str(&normalized_content[last_idx..]);
                new_normalized
            } else {
                apply_replacements_to_original(content, &replacements)?
            };
            if final_body == content {
                return Err(format!(
                    "No changes made to {}. Replacement produced identical content.",
                    path_str
                ));
            }
            let final_content = if bom.is_empty() {
                final_body
            } else {
                let mut s = String::with_capacity(bom.len() + final_body.len());
                s.push_str(bom);
                s.push_str(&final_body);
                s
            };

            if cancel_inner.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }

            atomic_write_checked(&full_path, &inspected_target, final_content.as_bytes()).await?;

            // Record undo history only after the write actually succeeded;
            // otherwise a failed write would leave a phantom snapshot.
            let mut undo_unavailable = false;
            if let Some(ref store) = undo_store {
                if let Some(bytes) = undo_bytes {
                    let post_hash = mehh_ai::sha256_bytes(final_content.as_bytes());
                    if !store.push_single_file_tx_with_permissions(
                        queue_key.clone(),
                        full_path.clone(),
                        inspected_target.clone(),
                        Some(bytes),
                        post_hash,
                        format!("edit {path_str}"),
                        Some(meta.permissions()),
                    ) {
                        undo_unavailable = true;
                    }
                } else {
                    undo_unavailable = true;
                }
                if undo_unavailable {
                    store.invalidate_file_with_key(&queue_key);
                }
            }

            let path_header = path_str.to_string();
            let diff = if raw_content.len() > MAX_DIFF_INPUT_BYTES
                || final_content.len() > MAX_DIFF_INPUT_BYTES
            {
                "(diff omitted: file exceeds 4 MiB diff limit)".to_string()
            } else {
                tokio::task::spawn_blocking(move || {
                    let raw_diff = similar::TextDiff::from_lines(&raw_content, &final_content)
                        .unified_diff()
                        .context_radius(3)
                        .header(&path_header, &path_header)
                        .to_string();
                    truncate_head(&raw_diff, MAX_DIFF_BYTES, "\n... [diff truncated]")
                })
                .await
                .map_err(|e| format!("Edit diff task failed: {e}"))?
            };

            let warning = if undo_unavailable {
                format!("\n\n{}", UNDO_UNAVAILABLE_WARNING)
            } else {
                String::new()
            };

            let details = json!({
                "diff": diff,
                "path": path_str,
            });

            Ok(AgentToolResult {
                content: vec![ToolResultContentBlock::Text(TextContent {
                    text: format!("Successfully edited {}.\n\n{}{}", path_str, diff, warning),
                    text_signature: None,
                })],
                details: Some(details),
                ..Default::default()
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_edit_tier2_fuzzy_trailing_whitespace_and_crlf() {
        let dir = crate::TempTestDir::new("edit_tier2");
        let file = dir.path().join("sample.rs");
        std::fs::write(&file, "fn a() {   \r\n    let x = 1;  \r\n}\r\n").unwrap();

        let tool = EditTool::new(dir.path().to_path_buf());
        let params = json!({
            "path": "sample.rs",
            "oldText": "fn a() {\n    let x = 1;\n}",
            "newText": "fn a() {\n    let x = 2;\n}"
        })
        .as_object()
        .unwrap()
        .clone();

        tool.execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let updated = std::fs::read_to_string(&file).unwrap();
        assert_eq!(updated, "fn a() {\r\n    let x = 2;\r\n}\r\n");
    }

    #[tokio::test]
    async fn test_edit_rejects_ambiguous_fuzzy_match_and_provides_hint_on_miss() {
        let dir = crate::TempTestDir::new("edit_ambig");
        let file = dir.path().join("dup.txt");
        std::fs::write(&file, "let value = 1;  \nlet value = 1;\n").unwrap();

        let tool = EditTool::new(dir.path().to_path_buf());
        let dup_params = json!({
            "path": "dup.txt",
            "oldText": "let value = 1;",
            "newText": "let value = 2;"
        })
        .as_object()
        .unwrap()
        .clone();
        let err_dup = tool
            .execute("tc1", dup_params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err_dup.contains("2"));

        std::fs::write(&file, "fn compute_total(items: &[i32]) -> i32 {\n    0\n}\n").unwrap();
        let miss_params = json!({
            "path": "dup.txt",
            "oldText": "fn compute_total(items: &[i64]) -> i64 {",
            "newText": "fn compute_total() {"
        })
        .as_object()
        .unwrap()
        .clone();
        let err_miss = tool
            .execute("tc2", miss_params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err_miss.contains("Closest match near line 1"));
    }

    #[tokio::test]
    async fn concurrent_edits_on_same_file_do_not_clobber() {
        let temp_dir = crate::TempTestDir::new("concurrent_edits");
        let file = temp_dir.path().join("concurrent.txt");
        std::fs::write(&file, "SECTION_A_START\nalpha\nSECTION_A_END\nSECTION_B_START\nbeta\nSECTION_B_END\n").unwrap();

        let tool = EditTool::new(temp_dir.path().to_path_buf());
        let tool_a = tool.clone();
        let tool_b = tool.clone();

        let task_a = tokio::spawn(async move {
            let params = serde_json::json!({
                "path": "concurrent.txt",
                "oldText": "alpha",
                "newText": "ALPHA_EDITED"
            })
            .as_object()
            .unwrap()
            .clone();
            tool_a.execute("tc_a", params, CancellationToken::new(), None).await
        });

        let task_b = tokio::spawn(async move {
            let params = serde_json::json!({
                "path": "concurrent.txt",
                "oldText": "beta",
                "newText": "BETA_EDITED"
            })
            .as_object()
            .unwrap()
            .clone();
            tool_b.execute("tc_b", params, CancellationToken::new(), None).await
        });

        let (res_a, res_b) = tokio::join!(task_a, task_b);
        assert!(res_a.unwrap().is_ok());
        assert!(res_b.unwrap().is_ok());

        let final_content = std::fs::read_to_string(&file).unwrap();
        assert!(final_content.contains("ALPHA_EDITED"));
        assert!(final_content.contains("BETA_EDITED"));
    }

    #[tokio::test]
    async fn edit_oversized_file_warns_that_undo_is_unavailable() {
        let dir = crate::TempTestDir::new("edit_oversized");
        let file = dir.path().join("huge.txt");
        // Snapshot cap is 4 MiB; make the original file larger than that so
        // push_snapshot cannot record it.
        let mut content = "fn keep() {}\n".to_string();
        content.push_str(&"x".repeat(5 * 1024 * 1024));
        content.push_str("\nUNIQUE_TARGET old\n");
        std::fs::write(&file, content.as_bytes()).unwrap();

        let undo_store = Arc::new(EditUndoStore::new());
        let tool = EditTool::new(dir.path().to_path_buf()).with_undo_store(undo_store.clone());
        let params = json!({
            "path": "huge.txt",
            "oldText": "UNIQUE_TARGET old",
            "newText": "UNIQUE_TARGET new"
        })
        .as_object()
        .unwrap()
        .clone();

        let res = tool
            .execute("tc_edit", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            text.contains("undo") && text.contains("unavailable"),
            "edit of an oversized file must warn that undo is unavailable, got: {}",
            &text[..text.len().min(200)]
        );

        // No snapshot was recorded, so undo_edit cannot revert the change.
        let undo = crate::UndoEditTool::new(dir.path().to_path_buf(), undo_store);
        let mut undo_params = serde_json::Map::new();
        undo_params.insert("path".to_string(), serde_json::json!("huge.txt"));
        let undo_err = undo
            .execute("tc_undo", undo_params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        let lower = undo_err.to_lowercase();
        assert!(
            lower.contains("undo") && lower.contains("unavailable"),
            "undo_edit must say undo is unavailable, got: {}",
            undo_err
        );
        assert!(
            !undo_err.contains("No previous edit history found"),
            "undo_edit must not report the old cryptic message, got: {}",
            undo_err
        );
    }

    #[test]
    fn apply_replacements_preserves_lf_on_rust_lifetime_line_followed_by_crlf_later() {
        // Odd number of `'a` lifetimes on the target line itself must not bleed
        // past `\n` into a later `\r\n` line and misclassify the line ending.
        let original = "fn foo<'a>(s: &'a str, b: &'a str) {\n    println!(\"{s}\");\n}\n// trailing\r\n";
        let needle = "b: &'a str";
        let start = original.find(needle).unwrap();
        let replacements = vec![MatchedReplacement {
            start,
            end: start + needle.len(),
            new_text: "b: &'a str,\n    c: &'a str".to_string(),
        }];
        let out = apply_replacements_to_original(original, &replacements).unwrap();
        assert!(
            out.contains("b: &'a str,\n    c: &'a str"),
            "must preserve LF, got: {out:?}"
        );
        assert!(
            !out.contains("b: &'a str,\r\n"),
            "must not convert LF to CRLF on lifetime line: {out:?}"
        );
    }

    #[test]
    fn apply_replacements_preserves_lf_on_single_quoted_string_with_double_quote() {
        let original = "const s = 'say \"hello';\n// trailing\r\n";
        let needle = "const s = 'say \"hello';";
        let start = original.find(needle).unwrap();
        let replacements = vec![MatchedReplacement {
            start,
            end: start + needle.len(),
            new_text: "const s = 'a';\nconst t = 'b';".to_string(),
        }];
        let out = apply_replacements_to_original(original, &replacements).unwrap();
        assert!(
            out.contains("const s = 'a';\nconst t = 'b';"),
            "must preserve LF after closed single-quoted string with inner double quote, got: {out:?}"
        );
        assert!(
            !out.contains("const s = 'a';\r\nconst t = 'b';"),
            "must not bleed past single-quoted string into later CRLF: {out:?}"
        );
    }

    #[tokio::test]
    async fn edit_rejects_oversized_file_before_reading() {
        let dir = crate::TempTestDir::new("edit_too_large");
        let file = dir.path().join("too_big.txt");
        {
            let f = std::fs::File::create(&file).unwrap();
            f.set_len(MAX_EDIT_FILE_BYTES + 1).unwrap();
        }

        let tool = EditTool::new(dir.path().to_path_buf());
        let params = json!({
            "path": "too_big.txt",
            "oldText": "a",
            "newText": "b"
        })
        .as_object()
        .unwrap()
        .clone();

        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("too large"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn edit_refuses_target_mismatch_at_queue_entry() {
        let dir = crate::TempTestDir::new("edit_target_mismatch");
        let file = dir.path().join("target.txt");
        let other = dir.path().join("other.txt");
        std::fs::write(&file, "hello").unwrap();
        std::fs::write(&other, "hello").unwrap();

        let tool = EditTool::new(dir.path().to_path_buf());
        let mut params = serde_json::Map::new();
        params.insert("path".into(), json!("target.txt"));
        params.insert("oldText".into(), json!("hello"));
        params.insert("newText".into(), json!("world"));
        params.insert(
            mehh_agent::INSPECTED_TARGET_ARG.into(),
            json!(other.to_string_lossy()),
        );

        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("changed since it was inspected"), "got: {err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello");
    }

    #[tokio::test]
    async fn write_then_oversized_edit_invalidates_undo_instead_of_deleting_file() {
        let dir = crate::TempTestDir::new("edit_c15_no_delete");
        let file = dir.path().join("big.txt");
        let store = Arc::new(EditUndoStore::new());
        let write_tool =
            crate::WriteTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
        let edit_tool = EditTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());

        let mut initial = "x".repeat(crate::undo_edit::MAX_SNAPSHOT_BYTES + 128);
        initial.push_str("\nUNIQUE_TARGET old\n");
        let wp = json!({ "path": "big.txt", "content": initial })
            .as_object()
            .unwrap()
            .clone();
        write_tool
            .execute("tc_w", wp, CancellationToken::new(), None)
            .await
            .unwrap();

        let ep = json!({
            "path": "big.txt",
            "oldText": "UNIQUE_TARGET old",
            "newText": "UNIQUE_TARGET new"
        })
        .as_object()
        .unwrap()
        .clone();
        let edit_res = edit_tool
            .execute("tc_e", ep, CancellationToken::new(), None)
            .await
            .unwrap();
        let edit_txt = match &edit_res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            edit_txt.contains("undo is unavailable"),
            "got: {edit_txt}"
        );

        let undo = crate::UndoEditTool::new(dir.path().to_path_buf(), store);
        let up = json!({ "path": "big.txt" }).as_object().unwrap().clone();
        let err = undo
            .execute("tc_u", up, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.to_lowercase().contains("unavailable"), "got: {err}");
        assert!(file.exists(), "undo must not delete the edited file");
        let on_disk = std::fs::read_to_string(&file).unwrap();
        assert!(on_disk.ends_with("UNIQUE_TARGET new\n"));
    }

    #[test]
    fn parse_edits_ignores_null_optional_keys_and_aliases() {
        let params = json!({
            "path": "a.txt",
            "edits": null,
            "oldText": null,
            "old_text": "before",
            "newText": null,
            "new_string": "after"
        })
        .as_object()
        .unwrap()
        .clone();

        let parsed = parse_edits(&params).expect("null edits and aliases must fall back");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].old_text, "before");
        assert_eq!(parsed[0].new_text, "after");
    }

    #[test]
    fn single_line_fuzzy_match_with_stripped_trailing_ws_requires_eol() {
        let matches = find_fuzzy_matches("let foobar = 1;\nlet x = foo   \n", "foo ");
        assert_eq!(matches.len(), 1, "must only match end-of-line foo: {matches:?}");
        assert_eq!(&"let foobar = 1;\nlet x = foo   \n"[matches[0].0..matches[0].1], "foo   ");
    }

    #[test]
    fn fuzzy_match_avoids_phantom_eof_blank_line_and_requires_real_trailing_newline() {
        assert!(find_fuzzy_matches("foo\n", "   \n").is_empty());
        assert!(find_fuzzy_matches("a   \n", "a\n\n").is_empty());
        assert!(find_fuzzy_matches("foo\nbar", "bar\n").is_empty());
        assert!(find_fuzzy_matches("foo  \n", "foo\n   ").is_empty());

        let blank_matches = find_fuzzy_matches("foo\n\n", "  \n");
        assert_eq!(blank_matches, vec![(4, 5)]);
    }

    #[tokio::test]
    async fn canceling_multi_edit_batch_is_rejected_as_noop() {
        let dir = crate::TempTestDir::new("edit_cancel_noop");
        let file = dir.path().join("sample.txt");
        std::fs::write(&file, "foo\nbar\n").unwrap();

        let store = std::sync::Arc::new(crate::EditUndoStore::new());
        let tool = EditTool::new(dir.path().to_path_buf()).with_undo_store(store.clone());
        let params = json!({
            "path": "sample.txt",
            "edits": [
                { "oldText": "foo", "newText": "foo\n" },
                { "oldText": "\nbar", "newText": "bar" }
            ]
        })
        .as_object()
        .unwrap()
        .clone();

        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("No changes made"), "got: {err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "foo\nbar\n");
        assert!(!store.has_snapshot(&file), "no-op edit must not record undo snapshot");
    }
}
