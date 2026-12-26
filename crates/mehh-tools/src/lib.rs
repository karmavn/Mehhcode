pub mod analyze;
pub mod apply_patch;
pub mod bash;
pub mod bm25;
pub mod core;
pub mod edit;
pub mod file_mutation_queue;
pub mod find;
pub mod grep;
pub mod ls;
pub mod powershell;
pub mod read;
pub mod session_spill;
pub mod undo_edit;
pub mod web;
pub mod write;

pub use analyze::AnalyzeTool;
pub use apply_patch::ApplyPatchTool;
pub use bash::BashTool;
pub use edit::EditTool;
pub use file_mutation_queue::with_file_mutation_queue;
pub use find::FindTool;
pub use grep::GrepTool;
pub use ls::LsTool;
pub use powershell::PowerShellTool;
pub use read::ReadTool;
pub use session_spill::{SessionSpillRegistry, SpillAccessHint};
#[cfg(unix)]
pub use mehh_sandbox::o_nofollow_flag;
pub use mehh_sandbox::create_restricted_file;
pub use undo_edit::{
    EditUndoStore, FileSnapshot, TransactionUndoReport, UndoEditTool, UndoOp, UndoTarget,
    UndoTransaction,
};
pub use web::{
    LazyWebRuntime, UrlPolicyChecker, WebConfig, WebFetchTool, WebProviderChoice,
    WebResearchTool, WebRuntime, WebSearchTool,
};
pub use write::WriteTool;

/// Evaluates whether a Phase 3 mechanism is enabled given explicit build selector
/// and finalized bundle mechanism list (`MEHH_BENCH_BUNDLE_MECHANISMS`).
///
/// When `MEHH_BENCH_VARIANT` is `"bundle"`, only mechanisms explicitly listed in
/// `MEHH_BENCH_BUNDLE_MECHANISMS` are enabled so rejected mechanisms can never be
/// activated implicitly.
pub fn bundle_mechanism_selected_from(
    variant: Option<&str>,
    bundle_mechanisms: Option<&str>,
    mechanism: &str,
) -> bool {
    match variant {
        Some("bundle") => match bundle_mechanisms {
            Some(list) => list
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .any(|item| item == mechanism),
            None => false,
        },
        _ => true,
    }
}

/// Returns true unless building `MEHH_BENCH_VARIANT="bundle"` without `mechanism`
/// in `MEHH_BENCH_BUNDLE_MECHANISMS`.
pub fn bundle_mechanism_selected(mechanism: &str) -> bool {
    bundle_mechanism_selected_from(
        option_env!("MEHH_BENCH_VARIANT"),
        option_env!("MEHH_BENCH_BUNDLE_MECHANISMS"),
        mechanism,
    )
}

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use mehh_agent::AgentTool;

pub type SharedSandboxConfig = Arc<RwLock<mehh_sandbox::SandboxConfig>>;

#[derive(Clone)]
pub struct ToolRuntimeOptions {
    pub web: WebConfig,
    pub undo_store: Arc<EditUndoStore>,
    pub path_policy: crate::core::context::PathPolicy,
    pub sandbox_config: SharedSandboxConfig,
    pub sandbox_explicit_network_off: Arc<std::sync::atomic::AtomicBool>,
    pub proxy_pool: Arc<mehh_sandbox::ProxyPool>,
    pub spill_registry: Option<Arc<SessionSpillRegistry>>,
    pub spill_hint: SpillAccessHint,
}

impl Default for ToolRuntimeOptions {
    fn default() -> Self {
        Self {
            web: WebConfig::default(),
            undo_store: Arc::new(EditUndoStore::new()),
            path_policy: crate::core::context::PathPolicy::Unrestricted,
            sandbox_config: Arc::new(RwLock::new(mehh_sandbox::SandboxConfig::default())),
            sandbox_explicit_network_off: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            proxy_pool: Arc::new(mehh_sandbox::ProxyPool::new()),
            spill_registry: None,
            spill_hint: SpillAccessHint::Disabled,
        }
    }
}

pub fn create_coding_tools(cwd: PathBuf) -> Vec<Arc<dyn AgentTool>> {
    create_coding_tools_with_web(cwd, WebConfig::default())
}

pub fn create_coding_tools_with_web(cwd: PathBuf, web: WebConfig) -> Vec<Arc<dyn AgentTool>> {
    #[expect(clippy::expect_used, reason = "built-in tool list is statically valid")]
    select_coding_tools_with_options(
        cwd,
        None,
        &[],
        ToolRuntimeOptions {
            web,
            ..ToolRuntimeOptions::default()
        },
    )
    .expect("built-in tool list is valid")
}

/// Variant of [`create_coding_tools`] parameterized with [`ToolRuntimeOptions`]
/// (web config, shared undo store, path policy, and live sandbox config).
pub fn create_coding_tools_with_options(
    cwd: PathBuf,
    options: ToolRuntimeOptions,
) -> Vec<Arc<dyn AgentTool>> {
    #[expect(clippy::expect_used, reason = "built-in tool list is statically valid")]
    select_coding_tools_with_options(cwd, None, &[], options).expect("built-in tool list is valid")
}

pub fn create_all_tools(cwd: PathBuf) -> Vec<Arc<dyn AgentTool>> {
    let all: Vec<String> = ALL_TOOL_NAMES.iter().map(|s| (*s).to_string()).collect();
    #[expect(clippy::expect_used, reason = "ALL_TOOL_NAMES contains only valid built-in tools")]
    select_coding_tools(cwd, Some(&all), &[]).expect("built-in tool list is valid")
}

pub const ALL_TOOL_NAMES: &[&str] = &[
    "read",
    "write",
    "edit",
    "apply_patch",
    "undo_edit",
    "bash",
    "grep",
    "find",
    "ls",
    "analyze",
    "powershell",
    "web_search",
    "web_fetch",
    "web_research",
];

/// Build only the requested tools and reject unknown names instead of silently
/// ignoring typos. PowerShell is opt-in when no explicit include list is given.
pub fn select_coding_tools(
    cwd: PathBuf,
    include: Option<&[String]>,
    exclude: &[String],
) -> anyhow::Result<Vec<Arc<dyn AgentTool>>> {
    select_coding_tools_with_options(cwd, include, exclude, ToolRuntimeOptions::default())
}

/// Variant of [`select_coding_tools`] sharing [`ToolRuntimeOptions`].
pub fn select_coding_tools_with_options(
    cwd: PathBuf,
    include: Option<&[String]>,
    exclude: &[String],
    options: ToolRuntimeOptions,
) -> anyhow::Result<Vec<Arc<dyn AgentTool>>> {
    let ToolRuntimeOptions {
        mut web,
        undo_store,
        path_policy,
        sandbox_config,
        sandbox_explicit_network_off,
        proxy_pool,
        spill_registry,
        spill_hint,
    } = options;
    for name in include.into_iter().flatten().chain(exclude.iter()) {
        if !ALL_TOOL_NAMES.contains(&name.as_str()) {
            anyhow::bail!(
                "Unknown tool name '{}'. Available tools: {}",
                name,
                ALL_TOOL_NAMES.join(", ")
            );
        }
    }

    let mut requested: std::collections::HashSet<String> = match include {
        Some(names) => names
            .iter()
            .filter(|name| match name.as_str() {
                "web_search" | "web_research" => {
                    web.enabled && web.provider != WebProviderChoice::Disabled
                }
                "web_fetch" => web.enabled,
                _ => true,
            })
            .cloned()
            .collect(),
        None => ALL_TOOL_NAMES
            .iter()
            .filter(|name| match **name {
                "powershell" => false,
                "web_search" | "web_research" => {
                    web.enabled && web.provider != WebProviderChoice::Disabled
                }
                "web_fetch" => web.enabled,
                _ => true,
            })
            .map(|name| (*name).to_string())
            .collect(),
    };
    for name in exclude {
        requested.remove(name);
    }

    let mut selected: Vec<Arc<dyn AgentTool>> = Vec::with_capacity(requested.len());
    let wants = |name: &str| requested.contains(name);

    if wants("read") {
        selected.push(Arc::new(
            ReadTool::new(cwd.clone())
                .with_path_policy(path_policy.clone())
                .with_sandbox_config(sandbox_config.clone()),
        ));
    }
    if wants("write") {
        selected.push(Arc::new(
            WriteTool::new(cwd.clone())
                .with_undo_store(undo_store.clone())
                .with_path_policy(path_policy.clone())
                .with_sandbox_config(sandbox_config.clone()),
        ));
    }
    if wants("edit") {
        selected.push(Arc::new(
            EditTool::new(cwd.clone())
                .with_undo_store(undo_store.clone())
                .with_path_policy(path_policy.clone())
                .with_sandbox_config(sandbox_config.clone()),
        ));
    }
    if wants("apply_patch") {
        selected.push(Arc::new(
            ApplyPatchTool::new(cwd.clone())
                .with_undo_store(undo_store.clone())
                .with_path_policy(path_policy.clone())
                .with_sandbox_config(sandbox_config.clone()),
        ));
    }
    if wants("undo_edit") {
        selected.push(Arc::new(
            UndoEditTool::new(cwd.clone(), undo_store)
                .with_path_policy(path_policy.clone())
                .with_sandbox_config(sandbox_config.clone()),
        ));
    }
    if wants("bash") {
        let mut tool = BashTool::new(cwd.clone())
            .with_path_policy(path_policy.clone())
            .with_sandbox_config(sandbox_config.clone())
            .with_proxy_pool(Arc::clone(&proxy_pool))
            .with_spill_hint(spill_hint);
        if let Some(ref reg) = spill_registry {
            tool = tool.with_spill_registry(Arc::clone(reg));
        }
        selected.push(Arc::new(tool));
    }
    if wants("grep") {
        selected.push(Arc::new(
            GrepTool::new(cwd.clone())
                .with_path_policy(path_policy.clone())
                .with_sandbox_config(sandbox_config.clone()),
        ));
    }
    if wants("find") {
        selected.push(Arc::new(
            FindTool::new(cwd.clone())
                .with_path_policy(path_policy.clone())
                .with_sandbox_config(sandbox_config.clone()),
        ));
    }
    if wants("ls") {
        selected.push(Arc::new(
            LsTool::new(cwd.clone())
                .with_path_policy(path_policy.clone())
                .with_sandbox_config(sandbox_config.clone()),
        ));
    }
    if wants("powershell") {
        let mut tool = PowerShellTool::new(cwd.clone())
            .with_path_policy(path_policy.clone())
            .with_sandbox_config(sandbox_config.clone())
            .with_proxy_pool(Arc::clone(&proxy_pool))
            .with_spill_hint(spill_hint);
        if let Some(ref reg) = spill_registry {
            tool = tool.with_spill_registry(Arc::clone(reg));
        }
        selected.push(Arc::new(tool));
    }
    if wants("analyze") {
        selected.push(Arc::new(
            AnalyzeTool::new(cwd)
                .with_path_policy(path_policy)
                .with_sandbox_config(sandbox_config.clone()),
        ));
    }

    if wants("web_search") || wants("web_fetch") || wants("web_research") {
        web.url_policy_checker = Some(Arc::new(crate::web::SandboxUrlPolicyChecker::new(
            sandbox_config.clone(),
            sandbox_explicit_network_off.clone(),
            web.url_policy_checker.take(),
        )));
        let runtime = Arc::new(LazyWebRuntime::new(web));
        if wants("web_search") {
            selected.push(Arc::new(
                WebSearchTool::lazy(runtime.clone())
                    .with_sandbox_config(sandbox_config.clone())
                    .with_sandbox_explicit_network_off(sandbox_explicit_network_off.clone()),
            ));
        }
        if wants("web_fetch") {
            selected.push(Arc::new(WebFetchTool::lazy(runtime.clone())));
        }
        if wants("web_research") {
            selected.push(Arc::new(
                WebResearchTool::lazy(runtime)
                    .with_sandbox_config(sandbox_config.clone())
                    .with_sandbox_explicit_network_off(sandbox_explicit_network_off.clone()),
            ));
        }
    }

    // Keep a stable order regardless of include ordering.
    selected.sort_by_key(|tool| {
        ALL_TOOL_NAMES
            .iter()
            .position(|name| *name == tool.name())
            .unwrap_or(usize::MAX)
    });
    Ok(selected)
}

#[cfg(test)]
pub(crate) struct TempTestDir(PathBuf);

#[cfg(test)]
impl TempTestDir {
    pub(crate) fn new(prefix: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mehh_tools_test_{prefix}_{}_{}",
            std::process::id(),
            id
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::prelude::*;
    use mehh_ai::ToolResultContentBlock;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn test_write_and_read_tool() {
        let temp_dir = TempTestDir::new("write_read");
        let write_tool = WriteTool::new(temp_dir.path().to_path_buf());
        let read_tool = ReadTool::new(temp_dir.path().to_path_buf());
        let cancel = CancellationToken::new();

        // 1. Write file with parent directories
        let write_params = json!({
            "path": "nested/sub/sample.txt",
            "content": "line 1\nline 2\nline 3\nline 4"
        })
        .as_object()
        .unwrap()
        .clone();

        let write_res = write_tool
            .execute("tc1", write_params, cancel.clone(), None)
            .await
            .unwrap();
        let write_text = match &write_res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text content"),
        };
        assert!(write_text.contains("Successfully wrote"));

        // 2. Read full file
        let read_params = json!({
            "path": "nested/sub/sample.txt"
        })
        .as_object()
        .unwrap()
        .clone();

        let read_res = read_tool
            .execute("tc2", read_params, cancel.clone(), None)
            .await
            .unwrap();
        let read_text = match &read_res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text content"),
        };
        let l1 = crate::core::text::format_anchored_line(
            1,
            crate::core::text::line_hash_tag("line 1"),
            "line 1",
        );
        let l2 = crate::core::text::format_anchored_line(
            2,
            crate::core::text::line_hash_tag("line 2"),
            "line 2",
        );
        let l3 = crate::core::text::format_anchored_line(
            3,
            crate::core::text::line_hash_tag("line 3"),
            "line 3",
        );
        let l4 = crate::core::text::format_anchored_line(
            4,
            crate::core::text::line_hash_tag("line 4"),
            "line 4",
        );
        assert_eq!(read_text, format!("{l1}\n{l2}\n{l3}\n{l4}"));

        // 2b. Read with raw=true omits hash anchors
        let raw_params = json!({
            "path": "nested/sub/sample.txt",
            "raw": true
        })
        .as_object()
        .unwrap()
        .clone();
        let raw_res = read_tool
            .execute("tc2b", raw_params, cancel.clone(), None)
            .await
            .unwrap();
        let raw_text = match &raw_res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text content"),
        };
        assert_eq!(raw_text, "line 1\nline 2\nline 3\nline 4");

        // 3. Read with offset and limit
        let offset_params = json!({
            "path": "nested/sub/sample.txt",
            "offset": 2,
            "limit": 2
        })
        .as_object()
        .unwrap()
        .clone();

        let offset_res = read_tool
            .execute("tc3", offset_params, cancel.clone(), None)
            .await
            .unwrap();
        let offset_text = match &offset_res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text content"),
        };
        assert!(offset_text.contains(&format!("{l2}\n{l3}")));
        assert!(offset_text.contains("[Showing lines 2-3 of 4. Use offset=4 to read more.]"));

        // 4. Test image reading
        let dummy_png_bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        let image_path = temp_dir.path().join("photo.png");
        std::fs::write(&image_path, &dummy_png_bytes).unwrap();

        let img_params = json!({
            "path": "photo.png"
        })
        .as_object()
        .unwrap()
        .clone();

        let img_res = read_tool
            .execute("tc4", img_params, cancel.clone(), None)
            .await
            .unwrap();
        match &img_res.content[0] {
            ToolResultContentBlock::Image(img) => {
                assert_eq!(img.mime_type, "image/png");
                assert_eq!(img.data, BASE64_STANDARD.encode(&dummy_png_bytes));
            }
            _ => panic!("Expected image content block"),
        }
    }

    #[tokio::test]
    async fn test_edit_tool_and_crlf_preservation() {
        let temp_dir = TempTestDir::new("edit");
        let edit_tool = EditTool::new(temp_dir.path().to_path_buf());
        let cancel = CancellationToken::new();

        // 1. Test CRLF preservation with single edit
        let file_path = temp_dir.path().join("crlf_test.txt");
        let crlf_content = "first line\r\nsecond line\r\nthird line\r\n";
        std::fs::write(&file_path, crlf_content).unwrap();

        let edit_params = json!({
            "path": "crlf_test.txt",
            "oldText": "second line",
            "newText": "replaced line"
        })
        .as_object()
        .unwrap()
        .clone();

        let res = edit_tool
            .execute("tc1", edit_params, cancel.clone(), None)
            .await
            .unwrap();
        let res_text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text"),
        };
        assert!(res_text.contains("Successfully edited"));
        assert!(res.details.is_some());

        let modified_bytes = std::fs::read(&file_path).unwrap();
        let modified_str = String::from_utf8(modified_bytes).unwrap();
        assert_eq!(
            modified_str,
            "first line\r\nreplaced line\r\nthird line\r\n"
        );
        assert!(modified_str.contains("\r\n"));

        // 2. Error on missing oldText
        let missing_params = json!({
            "path": "crlf_test.txt",
            "oldText": "not present in file",
            "newText": "something"
        })
        .as_object()
        .unwrap()
        .clone();

        let err_missing = edit_tool
            .execute("tc2", missing_params, cancel.clone(), None)
            .await;
        assert!(err_missing.is_err());
        assert!(err_missing.unwrap_err().contains("Could not find edits[0]"));

        // 3. Error on ambiguous (multiple) occurrences
        let dup_file = temp_dir.path().join("dup_test.txt");
        std::fs::write(&dup_file, "same\nsame\n").unwrap();

        let dup_params = json!({
            "path": "dup_test.txt",
            "oldText": "same",
            "newText": "diff"
        })
        .as_object()
        .unwrap()
        .clone();

        let err_dup = edit_tool
            .execute("tc3", dup_params, cancel.clone(), None)
            .await;
        assert!(err_dup.is_err());
        assert!(err_dup.unwrap_err().contains("Found 2 occurrences"));

        // 4. Multiple edits
        let multi_file = temp_dir.path().join("multi_test.txt");
        std::fs::write(&multi_file, "alpha\nbeta\ngamma\n").unwrap();

        let multi_params = json!({
            "path": "multi_test.txt",
            "edits": [
                { "oldText": "alpha", "newText": "AAA" },
                { "oldText": "gamma", "newText": "CCC" }
            ]
        })
        .as_object()
        .unwrap()
        .clone();

        let multi_res = edit_tool
            .execute("tc4", multi_params, cancel.clone(), None)
            .await
            .unwrap();
        assert!(match &multi_res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.contains("Successfully edited"),
            _ => false,
        });

        let multi_str = std::fs::read_to_string(&multi_file).unwrap();
        assert_eq!(multi_str, "AAA\nbeta\nCCC\n");
    }

    #[tokio::test]
    async fn test_grep_tool() {
        let temp_dir = TempTestDir::new("grep");
        let grep_tool = GrepTool::new(temp_dir.path().to_path_buf());
        let cancel = CancellationToken::new();

        std::fs::write(temp_dir.path().join("a.txt"), "hello world\nsecond line").unwrap();
        std::fs::write(temp_dir.path().join("b.txt"), "HELLO WORLD\nthird line").unwrap();
        std::fs::write(temp_dir.path().join("c.rs"), "fn hello() {}").unwrap();

        // 1. Literal and case-sensitive
        let params1 = json!({
            "pattern": "hello",
            "literal": true,
            "ignoreCase": false
        })
        .as_object()
        .unwrap()
        .clone();

        let res1 = grep_tool
            .execute("tc1", params1, cancel.clone(), None)
            .await
            .unwrap();
        let text1 = match &res1.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text"),
        };
        assert!(text1.contains("a.txt:1:hello world"));
        assert!(text1.contains("c.rs:1:fn hello() {}"));
        assert!(!text1.contains("b.txt"));

        // 2. Case-insensitive and glob filtered
        let params2 = json!({
            "pattern": "hello",
            "glob": "*.rs",
            "ignoreCase": true
        })
        .as_object()
        .unwrap()
        .clone();

        let res2 = grep_tool
            .execute("tc2", params2, cancel.clone(), None)
            .await
            .unwrap();
        let text2 = match &res2.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text"),
        };
        assert!(text2.contains("c.rs:1:fn hello() {}"));
        assert!(!text2.contains("a.txt"));
    }

    #[tokio::test]
    async fn test_find_tool() {
        let temp_dir = TempTestDir::new("find");
        let find_tool = FindTool::new(temp_dir.path().to_path_buf());
        let cancel = CancellationToken::new();

        std::fs::create_dir_all(temp_dir.path().join("src")).unwrap();
        std::fs::write(temp_dir.path().join("src/lib.rs"), "// lib").unwrap();
        std::fs::write(temp_dir.path().join("src/main.rs"), "// main").unwrap();
        std::fs::write(temp_dir.path().join("README.md"), "# Readme").unwrap();

        // 1. Glob match
        let params1 = json!({
            "pattern": "*.rs"
        })
        .as_object()
        .unwrap()
        .clone();

        let res1 = find_tool
            .execute("tc1", params1, cancel.clone(), None)
            .await
            .unwrap();
        let text1 = match &res1.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text"),
        };
        assert!(text1.contains("src/lib.rs"));
        assert!(text1.contains("src/main.rs"));
        assert!(!text1.contains("README.md"));

        // 2. Substring fallback match
        let params2 = json!({
            "pattern": "readme"
        })
        .as_object()
        .unwrap()
        .clone();

        let res2 = find_tool
            .execute("tc2", params2, cancel.clone(), None)
            .await
            .unwrap();
        let text2 = match &res2.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text"),
        };
        assert!(text2.contains("README.md"));
    }

    #[tokio::test]
    async fn test_ls_tool() {
        let temp_dir = TempTestDir::new("ls");
        let ls_tool = LsTool::new(temp_dir.path().to_path_buf());
        let cancel = CancellationToken::new();

        std::fs::create_dir_all(temp_dir.path().join("dir_b")).unwrap();
        std::fs::create_dir_all(temp_dir.path().join("dir_a")).unwrap();
        std::fs::write(temp_dir.path().join("file_z.txt"), "z").unwrap();
        std::fs::write(temp_dir.path().join("file_a.txt"), "a").unwrap();

        let params = json!({}).as_object().unwrap().clone();
        let res = ls_tool
            .execute("tc1", params, cancel.clone(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text"),
        };

        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, vec!["dir_a/", "dir_b/", "file_a.txt", "file_z.txt"]);
    }

    #[tokio::test]
    async fn test_bash_tool() {
        let temp_dir = TempTestDir::new("bash");
        let bash_tool = BashTool::new(temp_dir.path().to_path_buf());
        let cancel = CancellationToken::new();

        // 1. Success command
        let params1 = json!({
            "command": "echo test_bash_12345"
        })
        .as_object()
        .unwrap()
        .clone();

        let res1 = bash_tool
            .execute("tc1", params1, cancel.clone(), None)
            .await
            .unwrap();
        let text1 = match &res1.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text"),
        };
        assert!(text1.contains("test_bash_12345"));

        // 2. Non-zero exit code preserves sandbox details as is_error=true
        let params2 = json!({
            "command": "exit 42"
        })
        .as_object()
        .unwrap()
        .clone();

        let res2 = bash_tool
            .execute("tc2", params2, cancel.clone(), None)
            .await
            .unwrap();
        assert_eq!(res2.is_error, Some(true));
        let text2 = match &res2.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text"),
        };
        assert!(text2.contains("42"), "got: {text2}");
        assert!(res2.details.as_ref().and_then(|d| d.get("sandbox")).is_some());
    }

    #[test]
    fn test_create_coding_tools() {
        let tools = create_coding_tools(PathBuf::from("."));
        assert_eq!(tools.len(), 13);
        let names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        assert_eq!(
            names,
            vec![
                "read",
                "write",
                "edit",
                "apply_patch",
                "undo_edit",
                "bash",
                "grep",
                "find",
                "ls",
                "analyze",
                "web_search",
                "web_fetch",
                "web_research",
            ]
        );
    }

    #[test]
    fn create_coding_tools_excludes_powershell_while_create_all_tools_includes_it() {
        let default_tools = create_coding_tools(PathBuf::from("."));
        assert_eq!(default_tools.len(), 13);
        assert!(!default_tools.iter().any(|t| t.name() == "powershell"));

        let all_names: Vec<String> = ALL_TOOL_NAMES.iter().map(|s| (*s).to_string()).collect();
        let all_tools = select_coding_tools(PathBuf::from("."), Some(&all_names), &[]).unwrap();
        assert_eq!(all_tools.len(), 14);
        assert!(all_tools.iter().any(|t| t.name() == "powershell"));

        // select_coding_tools with include
        let selected = select_coding_tools(
            PathBuf::from("."),
            Some(&["powershell".to_string(), "bash".to_string()]),
            &[],
        )
        .unwrap();
        assert_eq!(selected.len(), 2);

        // select_coding_tools with exclude
        let without_bash = select_coding_tools(
            PathBuf::from("."),
            None,
            &["bash".to_string()],
        )
        .unwrap();
        assert_eq!(without_bash.len(), 12);
        assert!(!without_bash.iter().any(|t| t.name() == "bash"));

        let research_only = select_coding_tools(
            PathBuf::from("."),
            Some(&["web_research".to_string()]),
            &[],
        )
        .unwrap();
        assert_eq!(research_only.len(), 1);
        assert_eq!(research_only[0].name(), "web_research");

        let without_research = select_coding_tools(
            PathBuf::from("."),
            None,
            &["web_research".to_string()],
        )
        .unwrap();
        assert_eq!(without_research.len(), 12);
        assert!(!without_research.iter().any(|t| t.name() == "web_research"));
    }

    #[test]
    fn test_web_config_omits_disabled_tools() {
        let disabled_all = create_coding_tools_with_web(
            PathBuf::from("."),
            WebConfig {
                enabled: false,
                ..Default::default()
            },
        );
        assert_eq!(disabled_all.len(), 10);
        assert!(!disabled_all.iter().any(|t| {
            matches!(t.name(), "web_search" | "web_fetch" | "web_research")
        }));

        let disabled_provider = create_coding_tools_with_web(
            PathBuf::from("."),
            WebConfig {
                provider: WebProviderChoice::Disabled,
                ..Default::default()
            },
        );
        assert_eq!(disabled_provider.len(), 11);
        assert!(!disabled_provider.iter().any(|t| t.name() == "web_search"));
        assert!(!disabled_provider.iter().any(|t| t.name() == "web_research"));
        assert!(disabled_provider.iter().any(|t| t.name() == "web_fetch"));
    }

    #[tokio::test]
    async fn create_coding_tools_with_options_shares_provided_store() {
        let temp_dir = TempTestDir::new("shared_undo_store");
        let store = Arc::new(EditUndoStore::new());
        let tools = create_coding_tools_with_options(
            temp_dir.path().to_path_buf(),
            ToolRuntimeOptions {
                undo_store: store.clone(),
                ..ToolRuntimeOptions::default()
            },
        );
        let patch_tool = tools
            .iter()
            .find(|t| t.name() == "apply_patch")
            .expect("apply_patch should be included by default");
        let undo_tool = tools
            .iter()
            .find(|t| t.name() == "undo_edit")
            .expect("undo_edit should be included by default");

        let patch = "*** Begin Patch\n*** Add File: created.txt\n+hello\n*** End Patch\n";
        patch_tool
            .execute(
                "tc_patch",
                json!({ "patch": patch }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("apply_patch succeeds");
        assert!(store.has_transaction());
        assert!(temp_dir.path().join("created.txt").exists());

        undo_tool
            .execute(
                "tc_undo",
                serde_json::Map::new(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("undo_edit reverts apply_patch transaction via shared store");
        assert!(!store.has_transaction());
        assert!(!temp_dir.path().join("created.txt").exists());
    }

    #[tokio::test]
    async fn test_read_tool_bom_and_trailing_newline_line_count() {
        let temp_dir = TempTestDir::new("read_bom_nl");
        let file_path = temp_dir.path().join("sample_bom.txt");
        let bom_content = "\u{feff}first line\nsecond line\n";
        std::fs::write(&file_path, bom_content.as_bytes()).unwrap();

        let read_tool = ReadTool::new(temp_dir.path().to_path_buf());
        let params = json!({
            "path": "sample_bom.txt",
            "offset": 1,
            "limit": 10
        })
        .as_object()
        .unwrap()
        .clone();

        let res = read_tool
            .execute("tc_bom", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let text = match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("Expected text"),
        };

        // File has 2 lines; trailing newline must not inflate line count to 3
        assert!(!text.contains("3 lines total"), "Trailing newline caused off-by-one line count: {text}");
        assert!(!text.contains("[Showing lines 1-2 of 3"), "Trailing newline caused off-by-one pagination hint: {text}");
        assert!(!text.starts_with('\u{feff}'), "BOM was not stripped from read tool output");
    }

    #[tokio::test]
    async fn test_edit_tool_preserves_bom_and_matches_first_line() {
        let temp_dir = TempTestDir::new("edit_bom");
        let file_path = temp_dir.path().join("bom_code.rs");
        // Trailing whitespace requires tier-2 fuzzy matching on a file with BOM
        let bom_code = "\u{feff}fn main() {   \n    let x = 1;  \n}\n";
        std::fs::write(&file_path, bom_code.as_bytes()).unwrap();

        let edit_tool = EditTool::new(temp_dir.path().to_path_buf());
        let params = json!({
            "path": "bom_code.rs",
            "oldText": "fn main() {\n    let x = 1;\n}",
            "newText": "fn main() {\n    let x = 42;\n}"
        })
        .as_object()
        .unwrap()
        .clone();

        let res = edit_tool
            .execute("tc_edit_bom", params, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(match &res.content[0] {
            ToolResultContentBlock::Text(t) => t.text.contains("Successfully edited"),
            _ => false,
        });

        let updated_bytes = std::fs::read(&file_path).unwrap();
        let updated_str = String::from_utf8(updated_bytes).unwrap();
        assert!(updated_str.starts_with('\u{feff}'), "BOM must be preserved after edit");
        assert!(updated_str.contains("let x = 42;"));
    }

    #[tokio::test]
    async fn test_edit_tool_preserves_mixed_line_endings_without_wholesale_rewrite() {
        let temp_dir = TempTestDir::new("edit_mixed");
        let file_path = temp_dir.path().join("mixed.rs");
        // File is LF throughout, but contains an actual CRLF in one place
        let initial = "fn test() {\n    let crlf = \"\r\n\";\n    let y = 1;\n}\n";
        std::fs::write(&file_path, initial.as_bytes()).unwrap();

        let edit_tool = EditTool::new(temp_dir.path().to_path_buf());
        let params = json!({
            "path": "mixed.rs",
            "oldText": "let y = 1;",
            "newText": "let y = 2;"
        })
        .as_object()
        .unwrap()
        .clone();

        edit_tool
            .execute("tc_mixed", params, CancellationToken::new(), None)
            .await
            .unwrap();

        let updated = std::fs::read_to_string(&file_path).unwrap();
        assert_eq!(updated, "fn test() {\n    let crlf = \"\r\n\";\n    let y = 2;\n}\n");
    }

    #[tokio::test]
    async fn test_write_tool_honors_cancellation() {
        let temp_dir = TempTestDir::new("write_cancel");
        let write_tool = WriteTool::new(temp_dir.path().to_path_buf());
        let cancel = CancellationToken::new();
        cancel.cancel();

        let params = json!({
            "path": "cancelled.txt",
            "content": "should not be written"
        })
        .as_object()
        .unwrap()
        .clone();

        let res = write_tool.execute("tc_cancel", params, cancel, None).await;
        assert!(res.is_err(), "WriteTool must fail when cancelled");
        assert!(!temp_dir.path().join("cancelled.txt").exists(), "Cancelled write must not create file");
    }

    #[test]
    fn test_mutation_queue_key_resolves_dot_dot_before_file_creation() {
        let temp_dir = TempTestDir::new("key_dotdot");
        let direct = temp_dir.path().join("target.txt");
        let via_dotdot = temp_dir.path().join("subdir").join("..").join("target.txt");

        let key_direct = file_mutation_queue::get_mutation_queue_key(&direct);
        let key_dotdot = file_mutation_queue::get_mutation_queue_key(&via_dotdot);

        assert_eq!(
            key_direct, key_dotdot,
            "Mutation queue keys must resolve '..' components identically before file creation"
        );
    }

    #[tokio::test]
    async fn select_coding_tools_with_options_propagates_live_sandbox_and_path_policy() {
        let ws = TempTestDir::new("tools_opt_ws");
        let outside = TempTestDir::new("tools_opt_out");
        let outside_file = outside.path().join("outside.txt");
        std::fs::write(&outside_file, "secret").unwrap();

        let shared_sb = Arc::new(RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::ReadOnly,
            ..Default::default()
        }));

        let tools = select_coding_tools_with_options(
            ws.path().to_path_buf(),
            None,
            &[],
            ToolRuntimeOptions {
                path_policy: crate::core::context::PathPolicy::WorkspaceOnly(vec![ws
                    .path()
                    .to_path_buf()]),
                sandbox_config: shared_sb.clone(),
                ..ToolRuntimeOptions::default()
            },
        )
        .unwrap();

        let read_tool = tools.iter().find(|t| t.name() == "read").unwrap();
        let read_err = read_tool
            .execute(
                "r1",
                json!({ "path": outside_file.to_string_lossy() })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(read_err.contains("outside the allowed workspace"), "{read_err}");

        let bash_tool = tools.iter().find(|t| t.name() == "bash").unwrap();
        let ok_res = bash_tool
            .execute(
                "b1",
                json!({ "command": "echo sandbox_details_ok" })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let details = ok_res.details.expect("sandbox details must be attached");
        assert_eq!(details["sandbox"]["policy"], "read_only");
        assert_eq!(details["sandbox"]["network"], "off");
        assert!(details["sandbox"]["violation"].is_null());

        // Mutating shared_sb strictly updates behavior in-place without recreating tools.
        shared_sb.write().unwrap().strict = true;
        if cfg!(windows) {
            let strict_err = bash_tool
                .execute(
                    "b2",
                    json!({ "command": "echo blocked" })
                        .as_object()
                        .unwrap()
                        .clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap_err();
            assert!(strict_err.contains("Sandbox setup failed"), "{strict_err}");
        }
    }

    #[tokio::test]
    async fn bash_tool_classifies_sandbox_violation_structurally() {
        let ws = TempTestDir::new("bash_violation_structured");
        let bash_tool = BashTool::new(ws.path().to_path_buf());
        // Simulate OS permission denial command failure
        let cmd = if cfg!(windows) {
            "Write-Error 'Access is denied'; exit 1"
        } else {
            "echo 'Read-only file system' >&2; exit 1"
        };
        let res = bash_tool
            .execute(
                "v1",
                json!({ "command": cmd }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("classified sandbox violation returns AgentToolResult with is_error=true");
        assert_eq!(res.is_error, Some(true));
        let details = res.details.expect("sandbox details present");
        assert_eq!(details["sandbox"]["violation"]["kind"], "filesystem_denied");
    }

    #[tokio::test]
    async fn select_coding_tools_with_options_wires_sandbox_to_file_and_web_tools() {
        let ws = TempTestDir::new("part2_sb_wiring_ws");
        let extra = TempTestDir::new("part2_sb_wiring_extra");
        let undo_store = Arc::new(EditUndoStore::new());
        let shared_sb = Arc::new(RwLock::new(mehh_sandbox::SandboxConfig {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Off,
            ..Default::default()
        }));
        let explicit_net_off = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Explicit `include` must still respect `web.enabled = false`.
        let web_disabled = select_coding_tools_with_options(
            ws.path().to_path_buf(),
            Some(&["web_search".to_string(), "web_fetch".to_string(), "read".to_string()]),
            &[],
            ToolRuntimeOptions {
                web: WebConfig {
                    enabled: false,
                    ..Default::default()
                },
                undo_store: undo_store.clone(),
                path_policy: crate::core::context::PathPolicy::Unrestricted,
                sandbox_config: shared_sb.clone(),
                sandbox_explicit_network_off: explicit_net_off.clone(),
                proxy_pool: Arc::new(mehh_sandbox::ProxyPool::new()),
                spill_registry: None,
                spill_hint: SpillAccessHint::Disabled,
            },
        )
        .unwrap();
        assert_eq!(web_disabled.len(), 1);
        assert_eq!(web_disabled[0].name(), "read");

        let tools = select_coding_tools_with_options(
            ws.path().to_path_buf(),
            None,
            &[],
            ToolRuntimeOptions {
                web: WebConfig::default(),
                undo_store,
                path_policy: crate::core::context::PathPolicy::Unrestricted,
                sandbox_config: shared_sb.clone(),
                sandbox_explicit_network_off: explicit_net_off.clone(),
                proxy_pool: Arc::new(mehh_sandbox::ProxyPool::new()),
                spill_registry: None,
                spill_hint: SpillAccessHint::Disabled,
            },
        )
        .unwrap();

        let write_tool = tools.iter().find(|t| t.name() == "write").unwrap();
        let edit_tool = tools.iter().find(|t| t.name() == "edit").unwrap();
        let patch_tool = tools.iter().find(|t| t.name() == "apply_patch").unwrap();
        let undo_tool = tools.iter().find(|t| t.name() == "undo_edit").unwrap();
        let web_search = tools.iter().find(|t| t.name() == "web_search").unwrap();
        let web_fetch = tools.iter().find(|t| t.name() == "web_fetch").unwrap();

        // Extra outside directory blocked until added to extra_writable_roots.
        let extra_file = extra.path().join("ok.txt");
        let err_out = write_tool
            .execute(
                "w1",
                json!({ "path": extra_file.to_string_lossy(), "content": "hi" })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(err_out.contains("outside the allowed workspace"), "{err_out}");

        shared_sb
            .write()
            .unwrap()
            .extra_writable_roots
            .push(extra.path().to_path_buf());
        write_tool
            .execute(
                "w2",
                json!({ "path": extra_file.to_string_lossy(), "content": "hi" })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .expect("extra_writable_roots allows write");

        // Switching live sandbox to ReadOnly blocks Write, Edit, ApplyPatch, and UndoEdit.
        shared_sb.write().unwrap().policy = mehh_sandbox::SandboxPolicy::ReadOnly;
        for (tool, params) in [
            (
                write_tool,
                json!({ "path": "a.txt", "content": "x" }),
            ),
            (
                edit_tool,
                json!({ "path": "a.txt", "oldText": "x", "newText": "y" }),
            ),
            (
                patch_tool,
                json!({ "patch": "*** Begin Patch\n*** Add File: a.txt\n+x\n*** End Patch" }),
            ),
            (undo_tool, json!({})),
        ] {
            let err = tool
                .execute(
                    "ro",
                    params.as_object().unwrap().clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap_err();
            assert!(err.contains("read-only"), "{}: {err}", tool.name());
        }

        // Default NetworkMode::Off with explicit_net_off=false must allow host web tools
        // (unless the domain is explicitly listed in denied_domains).
        use crate::web::UrlPolicyChecker;
        assert!(crate::web::check_sandbox_network_for_url(&shared_sb, false, None).is_ok());
        let checker = crate::web::SandboxUrlPolicyChecker::new(
            shared_sb.clone(),
            explicit_net_off.clone(),
            None,
        );
        checker
            .check_url("https://docs.rs/")
            .await
            .expect("default NetworkMode::Off with explicit_net_off=false allows host web");

        // Explicit network=off blocks WebSearch and WebFetch; Allowlist blocks unlisted domain.
        explicit_net_off.store(true, std::sync::atomic::Ordering::Release);
        let ws_err = web_search
            .execute(
                "ws1",
                json!({ "query": "rust" }).as_object().unwrap().clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(ws_err.contains("network=off"), "{ws_err}");

        let wf_off_err = web_fetch
            .execute(
                "wf0",
                json!({ "url": "https://docs.rs/" })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(wf_off_err.contains("network=off"), "{wf_off_err}");

        explicit_net_off.store(false, std::sync::atomic::Ordering::Release);
        {
            let mut cfg = shared_sb.write().unwrap();
            cfg.network = mehh_sandbox::NetworkMode::Allowlist;
            cfg.allowed_domains = vec!["docs.rs".to_string()];
        }
        let wf_err = web_fetch
            .execute(
                "wf1",
                json!({ "url": "https://evil.example.com/" })
                    .as_object()
                    .unwrap()
                    .clone(),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap_err();
        assert!(wf_err.contains("not allowed"), "{wf_err}");
    }

    #[test]
    fn dc_bundle_mechanism_allowlist() {
        assert!(!bundle_mechanism_selected_from(
            Some("bundle"),
            None,
            "verify"
        ));
        assert!(!bundle_mechanism_selected_from(
            Some("bundle"),
            Some(""),
            "loop"
        ));
        assert!(bundle_mechanism_selected_from(
            Some("bundle"),
            Some("verify, map, handoff"),
            "verify"
        ));
        assert!(bundle_mechanism_selected_from(
            Some("bundle"),
            Some("verify, map, handoff"),
            "handoff"
        ));
        assert!(!bundle_mechanism_selected_from(
            Some("bundle"),
            Some("verify, map, handoff"),
            "loop"
        ));
        assert!(bundle_mechanism_selected_from(Some("loop"), None, "loop"));
    }
}
