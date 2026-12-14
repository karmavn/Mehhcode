use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

/// Parses a tool-supplied status without silently turning typos into Pending.
fn parse_status(value: &str) -> Result<TodoStatus, String> {
    match value {
        "pending" => Ok(TodoStatus::Pending),
        "in_progress" => Ok(TodoStatus::InProgress),
        "completed" => Ok(TodoStatus::Completed),
        other => Err(format!(
            "Invalid status '{other}'. Expected pending, in_progress or completed"
        )),
    }
}

impl TodoStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
        }
    }

    pub fn checkbox(&self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::InProgress => "[/]",
            Self::Completed => "[x]",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: usize,
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoState {
    pub items: Vec<TodoItem>,
    next_id: usize,
}

impl Default for TodoState {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            next_id: 1,
        }
    }
}

const MAX_MOIM_BYTES: usize = 8192;
const MAX_MOIM_READ_BYTES: usize = 64 * 1024;
pub(crate) const MOIM_START: &str = "<working_checklist>";
pub(crate) const MOIM_END: &str = "</working_checklist>";
pub const CLEARED_CHECKLIST_BLOCK: &str =
    "<working_checklist>\nAll working tasks cleared.\n</working_checklist>";

/// Returns the `(start, end)` byte range of the last innermost closed
/// `<working_checklist>...</working_checklist>` block in `text`, if any.
pub(crate) fn last_closed_moim_span(text: &str) -> Option<(usize, usize)> {
    let mut search_end = text.len();
    while let Some(end_pos) = text[..search_end].rfind(MOIM_END) {
        let block_end = end_pos + MOIM_END.len();
        if let Some(start_pos) = text[..end_pos].rfind(MOIM_START) {
            return Some((start_pos, block_end));
        }
        search_end = end_pos;
    }
    None
}

/// Returns the `(start, end)` byte range of the final closed
/// `<working_checklist>...</working_checklist>` block only when it sits at the
/// trailing end of `text` (nothing but whitespace after it).
pub(crate) fn trailing_closed_moim_span(text: &str) -> Option<(usize, usize)> {
    let (start, end) = last_closed_moim_span(text)?;
    if text[end..].trim().is_empty() {
        Some((start, end))
    } else {
        None
    }
}

/// Returns ascending `(start, end)` spans of consecutive trailing closed
/// `<working_checklist>...</working_checklist>` blocks (stopping before any
/// non-whitespace text so literal tags inside user prose are preserved).
fn trailing_closed_moim_spans(text: &str) -> Vec<(usize, usize)> {
    let Some((last_start, last_end)) = trailing_closed_moim_span(text) else {
        return Vec::new();
    };
    let mut spans = vec![(last_start, last_end)];
    let mut cur_start = last_start;
    while let Some((prev_start, prev_end)) = last_closed_moim_span(&text[..cur_start]) {
        if !text[prev_end..cur_start].trim().is_empty() {
            break;
        }
        spans.push((prev_start, prev_end));
        cur_start = prev_start;
    }
    spans.reverse();
    spans
}

/// Returns ascending `(start, end)` spans of consecutive trailing system-generated
/// `<working_checklist>...</working_checklist>` blocks, stopping before any user prose
/// or non-generated `<working_checklist>` example block.
pub(crate) fn trailing_generated_moim_spans(text: &str) -> Vec<(usize, usize)> {
    let spans = trailing_closed_moim_spans(text);
    let mut generated = Vec::new();
    for &(s, e) in spans.iter().rev() {
        if is_generated_checklist_block(&text[s..e]) {
            generated.push((s, e));
        } else {
            break;
        }
    }
    generated.reverse();
    generated
}

/// Returns true when a `<working_checklist>...</working_checklist>` span matches
/// a system-generated checklist format rather than arbitrary user prose.
pub(crate) fn is_generated_checklist_block(block: &str) -> bool {
    let Some(inner) = block
        .strip_prefix(MOIM_START)
        .and_then(|s| s.strip_suffix(MOIM_END))
    else {
        return false;
    };
    let trimmed = inner.trim();
    trimmed == "All working tasks cleared."
        || trimmed.starts_with("Active tasks:")
        || trimmed.starts_with("Project Memory & Goals (MOIM.md):")
        || trimmed.starts_with("- [ ] ")
        || trimmed.starts_with("- [/] ")
        || trimmed.starts_with("- [x] ")
        || trimmed.starts_with("[ ] ")
        || trimmed.starts_with("[/] ")
        || trimmed.starts_with("[x] ")
}

/// Removes trailing system-generated `<working_checklist>...</working_checklist>` blocks from `text`,
/// stopping before any non-generated user prose block. Returns whether `text` changed.
pub(crate) fn strip_generated_moim_text(text: &mut String) -> bool {
    let spans = trailing_generated_moim_spans(text);
    if spans.is_empty() {
        return false;
    }
    let first_start = spans[0].0;
    let last_end = spans[spans.len() - 1].1;
    text.replace_range(first_start..last_end, "");
    true
}

/// Strips trailing system-generated `<working_checklist>` blocks when displaying stored messages to users.
pub(crate) fn strip_working_checklist_display(text: &str) -> String {
    if !text.contains(MOIM_START) {
        return text.to_string();
    }
    let mut out = text.to_string();
    if !strip_generated_moim_text(&mut out) {
        return text.to_string();
    }
    if out.trim().is_empty() {
        String::new()
    } else {
        out.trim_end().to_string()
    }
}

fn escape_working_checklist_tags(input: &str) -> std::borrow::Cow<'_, str> {
    if !input.contains('<') {
        return std::borrow::Cow::Borrowed(input);
    }
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if lower[i..].starts_with("</working_checklist>") {
            out.push_str("&lt;/working_checklist&gt;");
            i += "</working_checklist>".len();
        } else if lower[i..].starts_with("<working_checklist>") {
            out.push_str("&lt;working_checklist&gt;");
            i += "<working_checklist>".len();
        } else if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    std::borrow::Cow::Owned(out)
}

const MOIM_RACY_CLEAN_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

/// Cached reader for `<cwd>/.mehh/MOIM.md` keyed on `(mtime, len)` with a 2s racy-clean rule.
#[derive(Debug, Default)]
pub(crate) struct MoimFileCache {
    last_meta: Option<(std::time::SystemTime, u64)>,
    last_content: Option<String>,
    #[cfg(test)]
    pub(crate) read_count: usize,
}

impl MoimFileCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn invalidate(&mut self) {
        self.last_meta = None;
        self.last_content = None;
    }

    pub(crate) fn read_cached(&mut self, cwd: &Path) -> Option<String> {
        self.read_cached_at(cwd, std::time::SystemTime::now())
    }

    pub(crate) fn read_cached_at(
        &mut self,
        cwd: &Path,
        now: std::time::SystemTime,
    ) -> Option<String> {
        let mehh_dir = cwd.join(".mehh");
        let Ok(mehh_meta) = std::fs::symlink_metadata(&mehh_dir) else {
            self.last_meta = None;
            self.last_content = None;
            return None;
        };
        if crate::skills::is_link_metadata(&mehh_meta) {
            self.last_meta = None;
            self.last_content = None;
            return None;
        }
        let moim_path = mehh_dir.join("MOIM.md");
        let Ok(moim_meta) = std::fs::symlink_metadata(&moim_path) else {
            self.last_meta = None;
            self.last_content = None;
            return None;
        };
        if crate::skills::is_link_metadata(&moim_meta) {
            self.last_meta = None;
            self.last_content = None;
            return None;
        }
        let mtime = moim_meta.modified().ok();
        let len = moim_meta.len();
        if let (Some(mtime), Some((cached_mtime, cached_len))) = (mtime, self.last_meta) {
            if cached_mtime == mtime
                && cached_len == len
                && now
                    .duration_since(mtime)
                    .is_ok_and(|age| age > MOIM_RACY_CLEAN_WINDOW)
            {
                return self.last_content.clone();
            }
        }
        #[cfg(test)]
        {
            self.read_count += 1;
        }
        let fresh = read_bounded_moim(cwd);
        self.last_meta = mtime.filter(|_| fresh.is_some()).map(|t| (t, len));
        self.last_content = fresh.clone();
        fresh
    }
}

pub(crate) fn read_bounded_moim(cwd: &Path) -> Option<String> {
    use std::io::Read;
    let mehh_dir = cwd.join(".mehh");
    let mehh_meta = std::fs::symlink_metadata(&mehh_dir).ok()?;
    if crate::skills::is_link_metadata(&mehh_meta) {
        return None;
    }
    let moim_path = mehh_dir.join("MOIM.md");
    let moim_meta = std::fs::symlink_metadata(&moim_path).ok()?;
    if crate::skills::is_link_metadata(&moim_meta) {
        return None;
    }
    let canon_cwd = std::fs::canonicalize(cwd).ok()?;
    let canon_mehh = std::fs::canonicalize(&mehh_dir).ok()?;
    if !canon_mehh.starts_with(&canon_cwd) || !canon_mehh.is_dir() {
        return None;
    }
    let canon_moim = std::fs::canonicalize(&moim_path).ok()?;
    if !canon_moim.starts_with(&canon_mehh) || !canon_moim.is_file() {
        return None;
    }

    let file = std::fs::File::open(&canon_moim).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_MOIM_READ_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;

    let raw = match std::str::from_utf8(&buf) {
        Ok(s) => s,
        Err(err) if err.error_len().is_none() => {
            // Trailing incomplete multi-byte sequence caused by the read cap.
            std::str::from_utf8(&buf[..err.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };

    let clean = mehh_ai::strip_utf8_bom(raw);
    let clamped = if clean.len() > MAX_MOIM_BYTES {
        let mut end = MAX_MOIM_BYTES;
        while end > 0 && !clean.is_char_boundary(end) {
            end -= 1;
        }
        &clean[..end]
    } else {
        clean
    };
    Some(clamped.to_string())
}

impl TodoState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, content: String) -> usize {
        let used: HashSet<usize> = self.items.iter().map(|item| item.id).collect();
        let mut id = self.next_id;
        while used.contains(&id) {
            id = if id == usize::MAX { 1 } else { id + 1 };
        }
        self.next_id = id.saturating_add(1);
        self.items.push(TodoItem {
            id,
            content,
            status: TodoStatus::Pending,
        });
        id
    }

    pub fn update(
        &mut self,
        id: usize,
        status: Option<TodoStatus>,
        content: Option<String>,
    ) -> bool {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            if let Some(s) = status {
                item.status = s;
            }
            if let Some(c) = content {
                item.content = c;
            }
            true
        } else {
            false
        }
    }

    pub fn replace(&mut self, new_items: Vec<TodoItem>) {
        self.next_id = new_items
            .iter()
            .map(|i| i.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.items = new_items;
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.next_id = 1;
    }

    fn format_checklist_block(
        tasks: Option<&[TodoItem]>,
        moim_trimmed: Option<&str>,
    ) -> Option<String> {
        let items = tasks.filter(|t| !t.is_empty());
        let moim = moim_trimmed.filter(|s| !s.is_empty());
        if items.is_none() && moim.is_none() {
            return None;
        }

        let mut block = String::from("<working_checklist>\n");
        if let Some(items) = items {
            block.push_str("Active tasks:\n");
            for item in items {
                block.push_str(&format!(
                    "{} #{} {} ({})\n",
                    item.status.checkbox(),
                    item.id,
                    escape_working_checklist_tags(&item.content),
                    item.status.as_str()
                ));
            }
        }
        if let Some(trimmed) = moim {
            if items.is_some() {
                block.push('\n');
            }
            block.push_str("Project Memory & Goals (MOIM.md):\n");
            block.push_str(&escape_working_checklist_tags(trimmed));
            block.push('\n');
        }
        block.push_str("</working_checklist>");
        Some(block)
    }

    pub fn format_tasks_block(&self) -> Option<String> {
        Self::format_checklist_block(Some(&self.items), None)
    }

    /// Computes both the combined `<working_checklist>` block and the `(MOIM.md-only block, sha256)`
    /// pair from a pre-read optional `MOIM.md` body without extra filesystem I/O.
    pub(crate) fn format_blocks_from_moim(
        &self,
        moim_raw: Option<&str>,
    ) -> (Option<String>, Option<(String, [u8; 32])>) {
        let trimmed = moim_raw.map(str::trim).filter(|s| !s.is_empty());
        let combined = Self::format_checklist_block(Some(&self.items), trimmed);
        let file_only = trimmed.and_then(|s| {
            let block = Self::format_checklist_block(None, Some(s))?;
            Some((block, mehh_ai::sha256_bytes(s.as_bytes())))
        });
        (combined, file_only)
    }

    pub fn format_moim_block(&self, cwd: &Path, trusted: bool) -> Option<String> {
        let moim = trusted.then(|| read_bounded_moim(cwd)).flatten();
        self.format_blocks_from_moim(moim.as_deref()).0
    }
}

#[derive(Debug, Clone)]
pub struct TodoTool {
    state: Arc<RwLock<TodoState>>,
}

impl TodoTool {
    pub fn new(state: Arc<RwLock<TodoState>>) -> Self {
        Self { state }
    }
}

fn format_todo_mutation_result(summary: String, block: Option<String>) -> AgentToolResult {
    match block {
        Some(b) => AgentToolResult::text(format!("{summary}\n\n{b}")),
        None => AgentToolResult::text(summary),
    }
}

#[async_trait]
impl AgentTool for TodoTool {
    fn name(&self) -> &str {
        "todo"
    }

    fn description(&self) -> &str {
        "Manage structured working tasks and goals. Mutations return the updated <working_checklist> snapshot in the tool result. Actions: 'add', 'update', 'replace', 'list', 'clear'."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["add", "update", "replace", "list", "clear"],
                    "description": "Operation to perform on the todo list"
                },
                "id": {
                    "type": "integer",
                    "description": "Item ID for 'update'"
                },
                "content": {
                    "type": "string",
                    "description": "Task description for 'add' or 'update'"
                },
                "status": {
                    "type": "string",
                    "enum": ["pending", "in_progress", "completed"],
                    "description": "Status for 'update'"
                },
                "items": {
                    "type": "array",
                    "description": "List of items for 'replace'",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "integer" },
                            "content": { "type": "string" },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed"]
                            }
                        },
                        "required": ["content"]
                    }
                }
            },
            "required": ["action"]
        })
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    fn is_read_only(&self) -> Option<bool> {
        None
    }

    fn is_safe_for_auto_approve(
        &self,
        args: &serde_json::Map<String, serde_json::Value>,
    ) -> Option<bool> {
        let is_list = args
            .get("action")
            .and_then(|v| v.as_str())
            .is_some_and(|a| a == "list");
        Some(is_list)
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Map<String, serde_json::Value>,
        _cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        let action = params
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'action'".to_string())?;

        match action {
            "add" => {
                let content = params
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "Parameter 'content' is required for action 'add'".to_string())?;

                let mut state = self.state.write().await;
                let id = state.add(content.to_string());
                let snapshot = state.format_tasks_block();
                Ok(format_todo_mutation_result(
                    format!("Added task #{}: {}", id, content),
                    snapshot,
                ))
            }
            "update" => {
                let id = params
                    .get("id")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| "Parameter 'id' is required for action 'update'".to_string())?
                    as usize;

                let status = match params.get("status").and_then(|v| v.as_str()) {
                    Some(s) => Some(parse_status(s)?),
                    None => None,
                };

                let content = params
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                let mut state = self.state.write().await;
                if state.update(id, status, content) {
                    let snapshot = state.format_tasks_block();
                    Ok(format_todo_mutation_result(
                        format!("Updated task #{}", id),
                        snapshot,
                    ))
                } else {
                    Err(format!("Task #{} not found", id))
                }
            }
            "replace" => {
                let items_val = params
                    .get("items")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| "Parameter 'items' array is required for 'replace'".to_string())?;

                // Reserve every explicit id first so generated ids cannot collide with one.
                let mut used_ids: HashSet<usize> = items_val
                    .iter()
                    .filter_map(|v| v.get("id").and_then(|x| x.as_u64()).map(|u| u as usize))
                    .collect();
                let mut next_fresh = 1usize;
                let mut claimed_explicit: HashSet<usize> = HashSet::new();

                let mut new_items = Vec::new();
                for item_val in items_val.iter() {
                    let explicit = item_val
                        .get("id")
                        .and_then(|v| v.as_u64())
                        .map(|u| u as usize);
                    let id = match explicit {
                        Some(u) if claimed_explicit.insert(u) => u,
                        // Missing or duplicate explicit id: allocate an unused
                        // id so every task remains targetable by id.
                        _ => {
                            while used_ids.contains(&next_fresh) && next_fresh < usize::MAX {
                                next_fresh += 1;
                            }
                            let fresh = next_fresh;
                            used_ids.insert(fresh);
                            next_fresh = next_fresh.saturating_add(1);
                            fresh
                        }
                    };
                    let content = item_val
                        .get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let status = match item_val.get("status").and_then(|v| v.as_str()) {
                        Some(s) => parse_status(s)?,
                        None => TodoStatus::Pending,
                    };

                    new_items.push(TodoItem { id, content, status });
                }

                let count = new_items.len();
                let mut state = self.state.write().await;
                state.replace(new_items);
                let snapshot = state
                    .format_tasks_block()
                    .unwrap_or_else(|| CLEARED_CHECKLIST_BLOCK.to_string());
                Ok(format_todo_mutation_result(
                    format!("Replaced working checklist with {} items.", count),
                    Some(snapshot),
                ))
            }
            "clear" => {
                let mut state = self.state.write().await;
                state.clear();
                Ok(format_todo_mutation_result(
                    "Cleared all working tasks.".to_string(),
                    Some(CLEARED_CHECKLIST_BLOCK.to_string()),
                ))
            }
            "list" => {
                let state = self.state.read().await;
                if state.items.is_empty() {
                    Ok(AgentToolResult::text("Working checklist is currently empty."))
                } else {
                    let mut out = String::from("Current working tasks:\n");
                    for item in &state.items {
                        out.push_str(&format!(
                            "{} #{} {} ({})\n",
                            item.status.checkbox(),
                            item.id,
                            item.content,
                            item.status.as_str()
                        ));
                    }
                    Ok(AgentToolResult::text(out))
                }
            }
            unknown => Err(format!(
                "Unknown action '{}'. Supported actions: 'add', 'update', 'replace', 'list', 'clear'",
                unknown
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_replace_saturates_max_id() {
        let mut state = TodoState::new();
        state.replace(vec![TodoItem {
            id: usize::MAX,
            content: "max".to_string(),
            status: TodoStatus::Pending,
        }]);
        assert_eq!(state.next_id, usize::MAX);
    }

    #[test]
    fn add_after_max_id_replace_does_not_reissue_an_existing_id() {
        let mut state = TodoState::new();
        state.replace(vec![TodoItem {
            id: usize::MAX,
            content: "max".to_string(),
            status: TodoStatus::Pending,
        }]);

        let id = state.add("next".to_string());
        assert_ne!(id, usize::MAX, "add must skip an already used id");
        let ids: Vec<usize> = state.items.iter().map(|i| i.id).collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1], "duplicate ids: {ids:?}");
        assert!(ids.iter().all(|i| *i != 0), "id 0 must not be issued");
    }

    #[test]
    fn test_add_after_max_id_replace_does_not_panic_or_wrap_to_zero() {
        let mut state = TodoState::new();
        state.replace(vec![TodoItem {
            id: usize::MAX,
            content: "max".to_string(),
            status: TodoStatus::Pending,
        }]);

        let id = state.add("next".to_string());
        assert_ne!(id, usize::MAX, "add must not reuse a saturated id");
        assert_ne!(id, 0, "overflow must not wrap to id 0: {:?}", state.items);
        assert_eq!(state.items.len(), 2);
    }

    #[tokio::test]
    async fn test_replace_assigns_unique_ids_when_missing() {
        let state = Arc::new(RwLock::new(TodoState::new()));
        let tool = TodoTool::new(state.clone());
        let mut params = serde_json::Map::new();
        params.insert("action".to_string(), json!("replace"));
        params.insert(
            "items".to_string(),
            json!([{ "id": 2, "content": "a" }, { "content": "b" }]),
        );

        tool.execute("test", params, CancellationToken::new(), None)
            .await
            .unwrap();

        let guard = state.read().await;
        let ids: Vec<usize> = guard.items.iter().map(|i| i.id).collect();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1], "duplicate ids: {ids:?}");
    }

    #[tokio::test]
    async fn test_replace_deduplicates_explicit_ids() {
        let state = Arc::new(RwLock::new(TodoState::new()));
        let tool = TodoTool::new(state.clone());
        let mut params = serde_json::Map::new();
        params.insert("action".to_string(), json!("replace"));
        params.insert(
            "items".to_string(),
            json!([{ "id": 1, "content": "a" }, { "id": 1, "content": "b" }]),
        );

        tool.execute("test", params, CancellationToken::new(), None)
            .await
            .unwrap();

        let guard = state.read().await;
        let ids: Vec<usize> = guard.items.iter().map(|i| i.id).collect();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], 1, "the first explicit id must be preserved");
        assert_ne!(ids[1], ids[0], "duplicate explicit ids: {ids:?}");
        drop(guard);

        // Both tasks must be reachable by their own id.
        for id in ids {
            let mut update = serde_json::Map::new();
            update.insert("action".to_string(), json!("update"));
            update.insert("id".to_string(), json!(id));
            update.insert("status".to_string(), json!("completed"));
            tool.execute("test", update, CancellationToken::new(), None)
                .await
                .unwrap();
        }

        let guard = state.read().await;
        assert!(
            guard.items.iter().all(|i| i.status == TodoStatus::Completed),
            "every replaced task must be targetable by id"
        );
    }

    #[test]
    fn format_moim_block_escapes_closing_tag_strips_bom_and_bounds_read() {
        let dir = crate::TempTestDir::new("todo_moim_escape");
        let mehh_dir = dir.path().join(".mehh");
        std::fs::create_dir_all(&mehh_dir).unwrap();
        let long_tail = "a".repeat(20_000);
        std::fs::write(
            mehh_dir.join("MOIM.md"),
            format!("\u{feff}Goal </working_checklist> inject\n{long_tail}"),
        )
        .unwrap();

        let mut state = TodoState::new();
        state.add("Task </WORKING_CHECKLIST> breakout".to_string());

        let block = state.format_moim_block(dir.path(), true).unwrap();
        assert_eq!(block.matches("</working_checklist>").count(), 1);
        assert!(block.contains("&lt;/working_checklist&gt;"));
        assert!(!block.contains('\u{feff}'));
        assert!(block.len() < 10_000);
    }

    #[test]
    fn wave4a_moim_rejects_symlink_mehh_dir_inside_cwd() {
        let dir = crate::TempTestDir::new("wave4a_moim_symlink_dir");
        let target_dir = dir.path().join("target_inside_cwd");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(target_dir.join("MOIM.md"), "Injected checklist").unwrap();
        let link_mehh = dir.path().join(".mehh");

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target_dir, &link_mehh).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&target_dir, &link_mehh).is_ok();

        if linked {
            assert_eq!(
                read_bounded_moim(dir.path()),
                None,
                "symlink .mehh directory inside cwd must still be rejected by read_bounded_moim"
            );
        }
    }

    #[test]
    fn moim_file_cache_respects_racy_clean_2s_window_and_reuses_old_unchanged_file() {
        let dir = crate::TempTestDir::new("moim_cache_racy");
        let mehh_dir = dir.path().join(".mehh");
        std::fs::create_dir_all(&mehh_dir).unwrap();
        let moim_path = mehh_dir.join("MOIM.md");
        std::fs::write(&moim_path, "goal_alpha").unwrap();
        let mtime = std::fs::metadata(&moim_path).unwrap().modified().unwrap();

        let mut cache = MoimFileCache::new();
        // Within 2s (racy-clean window): always reads from disk.
        assert_eq!(
            cache.read_cached_at(dir.path(), mtime + std::time::Duration::from_millis(500)),
            Some("goal_alpha".to_string())
        );
        assert_eq!(cache.read_count, 1);

        // Same-length rewrite inside 2s window MUST still be observed (never stale).
        std::fs::write(&moim_path, "goal_bravo").unwrap();
        assert_eq!(
            cache.read_cached_at(dir.path(), mtime + std::time::Duration::from_millis(500)),
            Some("goal_bravo".to_string())
        );
        assert_eq!(cache.read_count, 2);

        // Unchanged file strictly past 2s MUST reuse cached content without extra disk read.
        let mtime2 = std::fs::metadata(&moim_path).unwrap().modified().unwrap();
        assert_eq!(
            cache.read_cached_at(dir.path(), mtime2 + std::time::Duration::from_secs(3)),
            Some("goal_bravo".to_string())
        );
        assert_eq!(cache.read_count, 2);

        // If MOIM.md disappears, cache invalidates and returns None.
        std::fs::remove_file(&moim_path).unwrap();
        assert_eq!(
            cache.read_cached_at(dir.path(), mtime2 + std::time::Duration::from_secs(3)),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn audit_moim_rejects_windows_junction() {
        let dir = crate::TempTestDir::new("moim_junction");
        let target = dir.path().join("target_dir");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("MOIM.md"), "secret").unwrap();

        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let junction = ws.join(".mehh");
        let ok = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction.to_string_lossy(),
                &target.to_string_lossy(),
            ])
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            assert_eq!(read_bounded_moim(&ws), None);
            let mut cache = MoimFileCache::default();
            assert_eq!(
                cache.read_cached_at(&ws, std::time::SystemTime::now()),
                None
            );
        }
    }
}
