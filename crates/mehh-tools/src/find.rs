use std::path::PathBuf;
use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::core::context::{self, PathPolicy};

#[derive(Eq, PartialEq)]
struct BoundedHeapEntry(String);

impl Ord for BoundedHeapEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        crate::core::text::cmp_case_insensitive_deterministic(&self.0, &other.0)
    }
}

impl PartialOrd for BoundedHeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct BoundedSortedPaths {
    limit: usize,
    heap: std::collections::BinaryHeap<BoundedHeapEntry>,
}

impl BoundedSortedPaths {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            heap: std::collections::BinaryHeap::with_capacity(limit.min(FIND_MAX_RESULTS)),
        }
    }

    fn push_cow(&mut self, path: std::borrow::Cow<'_, str>) {
        if self.limit == 0 {
            return;
        }
        if self.heap.len() < self.limit {
            self.heap.push(BoundedHeapEntry(path.into_owned()));
            return;
        }
        if let Some(mut top) = self.heap.peek_mut() {
            if crate::core::text::cmp_case_insensitive_deterministic(path.as_ref(), &top.0)
                == std::cmp::Ordering::Less
            {
                *top = BoundedHeapEntry(path.into_owned());
            }
        }
    }

    fn into_sorted_vec(self) -> Vec<String> {
        let mut results: Vec<String> = self.heap.into_iter().map(|e| e.0).collect();
        crate::core::text::sort_strings_case_insensitive_deterministic(&mut results);
        results
    }
}

#[derive(Debug, Clone)]
pub struct FindTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub sandbox_config: Option<crate::SharedSandboxConfig>,
}

impl FindTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            path_policy: PathPolicy::Unrestricted,
            sandbox_config: None,
        }
    }

    pub fn with_path_policy(mut self, policy: PathPolicy) -> Self {
        self.path_policy = policy;
        self
    }

    pub fn with_sandbox_config(mut self, sandbox_config: crate::SharedSandboxConfig) -> Self {
        self.sandbox_config = Some(sandbox_config);
        self
    }

    fn resolve_path(&self, p: &str) -> Result<PathBuf, String> {
        context::resolve_read_path(&self.cwd, &self.path_policy, self.sandbox_config.as_ref(), p)
    }
}

const FIND_MAX_OUTPUT_BYTES: usize = 100 * 1024;
const FIND_MAX_RESULTS: usize = 5_000;

#[async_trait]
impl AgentTool for FindTool {
    fn name(&self) -> &str {
        "find"
    }

    fn description(&self) -> &str {
        "Find files by glob pattern or name (respects .gitignore). Narrow 'path' or use a more specific 'pattern' on large repositories."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern to match files, e.g. '*.rs' or 'src/**/*.rs'"
                },
                "path": {
                    "type": "string",
                    "description": "Directory to search in (default: current directory)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results (default: 200)"
                }
            },
            "required": ["pattern"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn is_read_only(&self) -> Option<bool> {
        Some(true)
    }

    fn is_speculatable(&self) -> bool {
        true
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

        let pattern_str = params
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'pattern'".to_string())?
            // globset treats '\' as an escape; accept Windows-style separators.
            .replace('\\', "/");

        let search_path_str = params
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(".")
            .to_string();

        let limit = match params.get("limit").filter(|v| !v.is_null()) {
            None => 200usize,
            Some(v) => {
                let n = v
                    .as_i64()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| "Invalid 'limit' parameter: expected integer >= 1".to_string())?;
                n.min(FIND_MAX_RESULTS as i64) as usize
            }
        };

        let search_path = self.resolve_path(&search_path_str)?;
        let explicit_protected = context::path_targets_protected_credential(&self.cwd, &search_path);
        let cwd = self.cwd.clone();
        let cancel_clone = cancel.clone();

        tokio::task::spawn_blocking(move || {
            let meta = match std::fs::metadata(&search_path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(format!("Path not found: {}", search_path_str));
                }
                Err(e) => {
                    return Err(format!("Failed to stat {}: {}", search_path_str, e));
                }
            };
            if !meta.is_dir() {
                return Err(format!("Not a directory: {}", search_path_str));
            }

            let has_glob_magic = pattern_str.chars().any(|c| matches!(c, '*' | '?' | '[' | '{'));

            let glob_matcher = if has_glob_magic {
                let pat = if !pattern_str.contains('/') {
                    format!("**/{}", pattern_str)
                } else {
                    pattern_str.clone()
                };
                let g = globset::GlobBuilder::new(&pat)
                    .case_insensitive(true)
                    .literal_separator(true)
                    .build()
                    .map_err(|e| format!("Invalid glob pattern '{}': {}", pattern_str, e))?;
                Some(g.compile_matcher())
            } else {
                None
            };

            let mut top_paths = BoundedSortedPaths::new(limit);
            let mut total_matched = 0usize;
            let mut total_bytes = 0usize;
            let mut byte_cap_reached = false;
            let mut result_cap_reached = false;
            let pat_lower = if !has_glob_magic {
                Some(pattern_str.to_lowercase())
            } else {
                None
            };
            let pat_is_ascii = pat_lower.as_deref().is_some_and(str::is_ascii);

            let matches_candidate =
                |rel_str: &str, _file_name: &str, rel_lower_opt: Option<&str>| -> bool {
                    if let Some(ref matcher) = glob_matcher {
                        if matcher.is_match(rel_str) {
                            return true;
                        }
                    }
                    if let Some(ref pat_l) = pat_lower {
                        if pat_is_ascii {
                            if let Some(rel_lower_slice) = rel_lower_opt {
                                return rel_lower_slice.contains(pat_l);
                            }
                            return crate::core::text::contains_ascii_ci(
                                rel_str.as_bytes(),
                                pat_l.as_bytes(),
                            );
                        }
                        return rel_str.to_lowercase().contains(pat_l);
                    }
                    false
                };

            // Try shared workspace index when search_path is inside cwd; fall back to
            // targeted WalkBuilder if search_path is outside cwd or index truncated a subdir search.
            let canon_cwd = context::canonicalize_lossy(&cwd);
            let canon_search = context::canonicalize_lossy(&search_path);
            let mut used_shared_index = false;
            if let Some(sub_prefix) = context::relative_components_if_within(&canon_search, &canon_cwd) {
                let sub_prefix = if sub_prefix == "." { String::new() } else { sub_prefix };
                let snap = crate::core::index::get_or_build_workspace_index(
                    &cwd,
                    explicit_protected,
                    Some(&cancel_clone),
                )?;
                if !(snap.truncated && !sub_prefix.is_empty()) {
                    used_shared_index = true;
                    for entry in snap.entries.iter() {
                        if cancel_clone.is_cancelled() {
                            return Err("Tool execution cancelled".to_string());
                        }
                        let rel_str = if sub_prefix.is_empty() {
                            entry.rel_path.as_str()
                        } else {
                            match context::strip_rel_dir_prefix(&entry.rel_path, &sub_prefix) {
                                Some(s) => s,
                                None => continue,
                            }
                        };
                        let pfx_len = entry.rel_path.len() - rel_str.len();
                        let file_name = &entry.rel_path[entry.file_name_start..];
                        let rel_lower_opt = pat_is_ascii.then(|| &entry.rel_lower[pfx_len..]);
                        if matches_candidate(rel_str, file_name, rel_lower_opt) {
                            if total_matched >= FIND_MAX_RESULTS {
                                result_cap_reached = true;
                                break;
                            }
                            total_matched += 1;
                            top_paths.push_cow(std::borrow::Cow::Borrowed(rel_str));
                        }
                    }
                }
            }

            if !used_shared_index {
                let walker = crate::core::index::build_workspace_walker(&search_path, explicit_protected);

                for entry_res in walker.build() {
                    if cancel_clone.is_cancelled() {
                        return Err("Tool execution cancelled".to_string());
                    }

                    let entry = match entry_res {
                        Ok(e) => e,
                        Err(_) => continue,
                    };

                    if entry.depth() == 0 || !entry.file_type().is_some_and(|ft| ft.is_file()) {
                        continue;
                    }

                    let file_path = entry.path();
                    let file_name = file_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let rel_path = file_path.strip_prefix(&search_path).unwrap_or(file_path);
                    let raw_lossy = rel_path.to_string_lossy();
                    let rel_str: std::borrow::Cow<'_, str> = if raw_lossy.contains('\\') {
                        std::borrow::Cow::Owned(raw_lossy.replace('\\', "/"))
                    } else {
                        raw_lossy
                    };

                    if matches_candidate(rel_str.as_ref(), file_name, None) {
                        if total_matched >= FIND_MAX_RESULTS {
                            result_cap_reached = true;
                            break;
                        }
                        total_matched += 1;
                        top_paths.push_cow(rel_str);
                    }
                }
            }

            if total_matched == 0 {
                return Ok(AgentToolResult::text("No files found"));
            }

            let limit_reached = total_matched > limit;
            let results = top_paths.into_sorted_vec();

            let out_cap = results
                .iter()
                .map(|r| r.len().saturating_add(1))
                .sum::<usize>()
                .min(FIND_MAX_OUTPUT_BYTES.saturating_add(64));
            let mut output = String::with_capacity(out_cap);
            for rel_str in results {
                let add_bytes = rel_str.len().saturating_add(1);
                if total_bytes.saturating_add(add_bytes) > FIND_MAX_OUTPUT_BYTES {
                    byte_cap_reached = true;
                    break;
                }
                if total_bytes > 0 {
                    output.push('\n');
                }
                output.push_str(&rel_str);
                total_bytes += add_bytes;
            }
            if byte_cap_reached {
                output.push_str(&format!(
                    "\n\n[Output truncated at {} byte limit] Narrow with 'path' or a more specific 'pattern'.",
                    FIND_MAX_OUTPUT_BYTES
                ));
            } else if limit_reached {
                output.push_str(&format!(
                    "\n\n[Reached limit of {} results] Narrow with 'path' or a more specific 'pattern'.",
                    limit
                ));
            }
            if result_cap_reached {
                output.push_str(&format!(
                    "\n\n[Stopped after {FIND_MAX_RESULTS} results] Narrow with 'path' or a more specific 'pattern'."
                ));
            }

            Ok(AgentToolResult::text(output))
        })
        .await
        .map_err(|e| format!("Find task failed: {e}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_find_skips_git_dir_and_honors_cancel() {
        let dir = crate::TempTestDir::new("find_git");
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main").unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();

        let tool = FindTool::new(dir.path().to_path_buf());
        let params = json!({ "pattern": "*" }).as_object().unwrap().clone();
        let res = tool
            .execute("tc", params.clone(), CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("main.rs"));
        assert!(!txt.contains(".git"));
        assert!(!txt.contains("HEAD"));

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(tool.execute("tc2", params, cancelled, None).await.is_err());

        let bad_glob = json!({ "pattern": "[abc" }).as_object().unwrap().clone();
        let err = tool
            .execute("tc3", bad_glob, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("Invalid glob"), "unexpected err: {err}");
    }

    #[tokio::test]
    async fn test_find_skips_protected_credentials_unless_explicitly_targeted() {
        let dir = crate::TempTestDir::new("find_protected");
        std::fs::create_dir_all(dir.path().join(".mehh")).unwrap();
        std::fs::create_dir_all(dir.path().join(".ssh")).unwrap();
        std::fs::write(dir.path().join(".mehh/cfg.json"), "{}").unwrap();
        std::fs::write(dir.path().join(".ssh/config"), "Host *").unwrap();
        std::fs::write(dir.path().join(".env"), "A=1").unwrap();
        std::fs::write(dir.path().join(".env.prod"), "A=2").unwrap();
        std::fs::write(dir.path().join("auth.json"), "{}").unwrap();
        std::fs::write(dir.path().join("mcp-auth.json"), "{}").unwrap();
        std::fs::write(dir.path().join("trust.json"), "{}").unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();

        let tool = FindTool::new(dir.path().to_path_buf());
        let params = json!({ "pattern": "*" }).as_object().unwrap().clone();
        let res = tool
            .execute("tc1", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("main.rs"));
        for hidden in [".mehh", ".ssh", ".env", "auth.json", "mcp-auth.json", "trust.json"] {
            assert!(!txt.contains(hidden), "must not leak {hidden}: {txt}");
        }

        let explicit = json!({ "pattern": "*", "path": ".mehh" })
            .as_object()
            .unwrap()
            .clone();
        let res2 = tool
            .execute("tc2", explicit, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt2 = match &res2.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt2.contains("cfg.json"), "got: {txt2}");
    }

    #[tokio::test]
    async fn test_find_exact_limit_match_count_does_not_report_reached_limit() {
        let dir = crate::TempTestDir::new("find_exact_limit");
        std::fs::write(dir.path().join("a.txt"), "1").unwrap();
        std::fs::write(dir.path().join("b.txt"), "2").unwrap();

        let tool = FindTool::new(dir.path().to_path_buf());
        let params = json!({ "pattern": "*.txt", "limit": 2 })
            .as_object()
            .unwrap()
            .clone();
        let res = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("a.txt") && txt.contains("b.txt"), "got: {txt}");
        assert!(
            !txt.contains("[Reached limit"),
            "exact match count == limit must not claim limit was reached: {txt}"
        );
    }

    #[tokio::test]
    async fn test_find_glob_respects_literal_separator() {
        let dir = crate::TempTestDir::new("find_literal_sep");
        std::fs::create_dir_all(dir.path().join("src/a")).unwrap();
        std::fs::write(dir.path().join("src/top.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/a/nested.rs"), "").unwrap();

        let tool = FindTool::new(dir.path().to_path_buf());
        let res = tool
            .execute(
                "tc1",
                json!({ "pattern": "src/*.rs" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("src/top.rs"), "got: {txt}");
        assert!(!txt.contains("nested.rs"), "single * must not cross /: {txt}");

        let res2 = tool
            .execute(
                "tc2",
                json!({ "pattern": "src/**/*.rs" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let txt2 = match &res2.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt2.contains("src/top.rs") && txt2.contains("src/a/nested.rs"), "got: {txt2}");
    }

    #[tokio::test]
    async fn find_bounded_heap_matches_full_sort_and_limit_truncation_order() {
        let inputs = vec![
            "sub/Zeta.rs",
            "beta.rs",
            "Alpha.rs",
            "alpha.rs",
            "sub/mid.rs",
            "docs/a_file.txt",
            "ALPHA.rs",
            "gamma.rs",
        ];
        let mut expected: Vec<String> = inputs.iter().map(|s| (*s).to_string()).collect();
        crate::core::text::sort_strings_case_insensitive_deterministic(&mut expected);
        expected.truncate(4);

        let mut heap = BoundedSortedPaths::new(4);
        for item in inputs {
            heap.push_cow(std::borrow::Cow::Borrowed(item));
        }
        assert_eq!(heap.into_sorted_vec(), expected);

        let dir = crate::TempTestDir::new("find_bounded_heap");
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        for rel in [
            "sub/Zeta.rs",
            "beta.rs",
            "Alpha.rs",
            "alpha.rs",
            "sub/mid.rs",
            "docs/a_file.txt",
        ] {
            std::fs::write(dir.path().join(rel), "").unwrap();
        }

        let tool = FindTool::new(dir.path().to_path_buf());
        let res = tool
            .execute(
                "tc_heap",
                json!({ "pattern": "*", "limit": 3 }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("[Reached limit of 3 results]"), "got: {txt}");
        assert!(
            txt.contains("] Narrow"),
            "expected narrowing hint after closing bracket: {txt}"
        );
        let lines: Vec<&str> = txt.lines().take(3).collect();
        assert_eq!(lines.len(), 3);

        // No-slash pattern must still match directory components via rel_str fallback.
        let sub_res = tool
            .execute(
                "tc_sub",
                json!({ "pattern": "sub" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let sub_txt = match &sub_res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            sub_txt.contains("sub/mid.rs") && sub_txt.contains("sub/Zeta.rs"),
            "no-slash pattern must fall back to rel_str for directory matches: {sub_txt}"
        );
    }

    #[tokio::test]
    async fn find_matches_unicode_and_slash_patterns_with_file_name_start() {
        let dir = crate::TempTestDir::new("find_unicode_subdir");
        let sub = dir.path().join("subdir_long_prefix");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("CAFÉ.rs"), "pub fn cafe() {}\n").unwrap();
        std::fs::write(sub.join("a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(dir.path().join("noise.txt"), "noise\n").unwrap();

        let tool = FindTool::new(dir.path().to_path_buf());

        // 1. Subdirectory search with shared index active (entry.file_name_start > rel_str.len() for "a.rs")
        let sub_res = tool
            .execute(
                "tc_sub_short",
                json!({ "pattern": "a", "path": "subdir_long_prefix" })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let sub_txt = match &sub_res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(sub_txt.contains("a.rs"), "expected a.rs in: {sub_txt}");
        assert!(!sub_txt.contains("noise.txt"));

        // 2. Non-ASCII case-insensitive pattern ("café" matches "CAFÉ.rs")
        let uni_res = tool
            .execute(
                "tc_uni",
                json!({ "pattern": "caf\u{00e9}" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let uni_txt = match &uni_res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            uni_txt.contains("subdir_long_prefix/CAF\u{00c9}.rs"),
            "expected Unicode casefolded match in: {uni_txt}"
        );

        // 3. Slash pattern ("prefix/a") must still match relative path inside subdir
        let slash_res = tool
            .execute(
                "tc_slash",
                json!({ "pattern": "prefix/a" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let slash_txt = match &slash_res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(slash_txt.contains("subdir_long_prefix/a.rs"), "got: {slash_txt}");
    }
}
