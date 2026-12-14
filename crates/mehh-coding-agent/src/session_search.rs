//! Read-only session history search/browse/read and web-fetch spill BM25 search tool.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use mehh_ai::{AssistantContentBlock, Message, ToolResultContentBlock, UserContent, UserContentBlock};

use crate::session::{SessionEntry, SessionEntryKind, SessionHeader};
use crate::tool_search::Bm25Index;

const MAX_SESSION_FILES: usize = 64;
const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 512 * 1024;
const MAX_SPILL_BYTES: usize = 4 * 1024 * 1024;
const MAX_SNIPPET_CHARS: usize = 400;
const MAX_READ_ENTRY_CHARS: usize = 2000;
const MAX_READ_TOTAL_CHARS: usize = 16000;

/// Read-only tool for browsing, reading, and BM25-searching past workspace sessions and spill files.
pub struct SessionSearchTool {
    cwd: PathBuf,
    session_dir_slot: Arc<RwLock<Option<PathBuf>>>,
}

impl SessionSearchTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            session_dir_slot: Arc::new(RwLock::new(None)),
        }
    }

    pub fn with_session_dir_slot(
        cwd: PathBuf,
        session_dir_slot: Arc<RwLock<Option<PathBuf>>>,
    ) -> Self {
        Self {
            cwd,
            session_dir_slot,
        }
    }
}

#[derive(Debug, Clone)]
struct SafeSessionFile {
    path: PathBuf,
    stem: String,
    session_id: String,
    timestamp: String,
    modified: SystemTime,
}

#[derive(Debug, Clone)]
struct ParsedSessionRecord {
    session_id: String,
    entry_id: String,
    role: String,
    timestamp: String,
    text: String,
}

#[derive(Debug, Clone)]
struct SessionOverview {
    session_id: String,
    timestamp: String,
    title: Option<String>,
    first_prompt: Option<String>,
    entry_count: usize,
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(max_chars).collect();
    format!("{prefix}…")
}

/// Reads a single `\n`-terminated line up to `max_bytes`.
/// Returns `Ok(None)` on EOF, `Ok(Some((consumed, None)))` when the line exceeds `max_bytes`
/// or hits `max_consume_bytes` (stopping in-loop at `max_consume_bytes` so giant no-newline
/// lines cannot exceed the file/total read budget), and `Ok(Some((consumed, Some(s))))` for
/// bounded lines.
fn read_bounded_line(
    reader: &mut BufReader<File>,
    max_bytes: usize,
    max_consume_bytes: usize,
) -> std::io::Result<Option<(usize, Option<String>)>> {
    let mut buf = Vec::new();
    let mut oversized = false;
    let mut consumed = 0usize;
    loop {
        if consumed >= max_consume_bytes {
            return Ok(Some((consumed, None)));
        }
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() && !oversized {
                return Ok(None);
            }
            if oversized {
                return Ok(Some((consumed, None)));
            }
            return Ok(Some((consumed, Some(String::from_utf8_lossy(&buf).into_owned()))));
        }
        let allowed = max_consume_bytes.saturating_sub(consumed).min(available.len());
        let slice = &available[..allowed];
        if let Some(nl_pos) = slice.iter().position(|&b| b == b'\n') {
            let chunk_len = nl_pos + 1;
            if !oversized && buf.len() + chunk_len <= max_bytes {
                buf.extend_from_slice(&slice[..nl_pos]);
                if buf.ends_with(b"\r") {
                    buf.pop();
                }
            } else {
                oversized = true;
            }
            reader.consume(chunk_len);
            consumed = consumed.saturating_add(chunk_len);
            if oversized {
                return Ok(Some((consumed, None)));
            }
            return Ok(Some((consumed, Some(String::from_utf8_lossy(&buf).into_owned()))));
        }
        if !oversized {
            if buf.len() + slice.len() <= max_bytes {
                buf.extend_from_slice(slice);
            } else {
                buf.clear();
                buf.shrink_to(0);
                oversized = true;
            }
        }
        reader.consume(allowed);
        consumed = consumed.saturating_add(allowed);
        if consumed >= max_consume_bytes {
            return Ok(Some((consumed, None)));
        }
    }
}

fn extract_text_from_message(message: &Message) -> Option<(&'static str, String)> {
    match message {
        Message::User(u) => {
            let text = match &u.content {
                UserContent::Text(s) => s.clone(),
                UserContent::Blocks(blocks) => blocks
                    .iter()
                    .filter_map(|b| match b {
                        UserContentBlock::Text(t) => Some(t.text.as_str()),
                        UserContentBlock::Image(_) => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(("user", trimmed.to_string()))
            }
        }
        Message::Assistant(a) => {
            let text = a
                .content
                .iter()
                .filter_map(|b| match b {
                    AssistantContentBlock::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(("assistant", trimmed.to_string()))
            }
        }
        Message::ToolResult(tr) => {
            let text = tr
                .content
                .iter()
                .filter_map(|b| match b {
                    ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
                    ToolResultContentBlock::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(("tool_result", trimmed.to_string()))
            }
        }
        Message::System(_) => None,
    }
}

fn inspect_header(path: &Path) -> Option<(String, String)> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(8 * 1024, file);
    let (_consumed, first_line) = read_bounded_line(&mut reader, MAX_LINE_BYTES, MAX_LINE_BYTES).ok()??;
    let line = first_line?;
    let header: SessionHeader = serde_json::from_str(mehh_ai::strip_utf8_bom(&line)).ok()?;
    Some((header.id, header.timestamp))
}

fn list_safe_session_files(
    cwd: &Path,
    active_session_dir: Option<&Path>,
    cancel: &CancellationToken,
) -> Result<Vec<SafeSessionFile>, String> {
    if cancel.is_cancelled() {
        return Err("Operation cancelled".to_string());
    }
    let dir = match active_session_dir {
        Some(custom) => custom.to_path_buf(),
        None => crate::session::session_dir_for_cwd(cwd)
            .map_err(|e| format!("Failed to resolve session directory: {e}"))?,
    };
    if !dir.exists() {
        return Ok(Vec::new());
    }
    if crate::skills::is_link_entry(&dir) {
        return Err("Refusing to read symlinked session directory".to_string());
    }
    let Ok(canon_dir) = std::fs::canonicalize(&dir) else {
        return Ok(Vec::new());
    };
    if !canon_dir.is_dir() {
        return Ok(Vec::new());
    }

    let entries = std::fs::read_dir(&dir)
        .map_err(|e| format!("Failed reading session directory '{}': {e}", dir.display()))?;
    let mut files = Vec::new();
    for entry in entries.flatten() {
        if cancel.is_cancelled() {
            return Err("Operation cancelled".to_string());
        }
        let path = entry.path();
        if crate::skills::is_link_entry(&path) {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(canon_file) = std::fs::canonicalize(&path) else {
            continue;
        };
        if canon_file.parent() != Some(canon_dir.as_path()) {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if stem.is_empty() {
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let (session_id, timestamp) = inspect_header(&canon_file)
            .unwrap_or_else(|| (stem.clone(), String::new()));
        files.push(SafeSessionFile {
            path: canon_file,
            stem,
            session_id,
            timestamp,
            modified,
        });
    }

    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| a.stem.cmp(&b.stem))
    });
    files.truncate(MAX_SESSION_FILES);
    Ok(files)
}

fn resolve_safe_session<'a>(
    files: &'a [SafeSessionFile],
    requested_id: &str,
) -> Option<&'a SafeSessionFile> {
    let trimmed = requested_id.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\', '\0']) || trimmed.contains("..") {
        return None;
    }
    files
        .iter()
        .find(|f| f.session_id == trimmed || f.stem == trimmed)
}

fn parse_session_file(
    sf: &SafeSessionFile,
    total_bytes_budget: &mut usize,
) -> (SessionOverview, Vec<ParsedSessionRecord>) {
    let mut overview = SessionOverview {
        session_id: sf.session_id.clone(),
        timestamp: sf.timestamp.clone(),
        title: None,
        first_prompt: None,
        entry_count: 0,
    };
    let mut records = Vec::new();
    let Ok(file) = File::open(&sf.path) else {
        return (overview, records);
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut file_bytes = 0usize;
    let mut line_idx = 0usize;

    while file_bytes < MAX_FILE_BYTES && *total_bytes_budget < MAX_TOTAL_BYTES {
        let remaining_budget = MAX_FILE_BYTES
            .saturating_sub(file_bytes)
            .min(MAX_TOTAL_BYTES.saturating_sub(*total_bytes_budget));
        let Ok(line_opt) = read_bounded_line(&mut reader, MAX_LINE_BYTES, remaining_budget) else {
            break;
        };
        let Some((consumed, maybe_line)) = line_opt else {
            break;
        };
        file_bytes = file_bytes.saturating_add(consumed);
        *total_bytes_budget = total_bytes_budget.saturating_add(consumed);
        line_idx += 1;
        let Some(line) = maybe_line else {
            // Line exceeded MAX_LINE_BYTES or remaining read budget; skip safely.
            continue;
        };

        if line_idx == 1 {
            if let Ok(header) = serde_json::from_str::<SessionHeader>(mehh_ai::strip_utf8_bom(&line)) {
                overview.session_id = header.id;
                overview.timestamp = header.timestamp;
                continue;
            }
        }
        let Ok(entry) = serde_json::from_str::<SessionEntry>(&line) else {
            continue;
        };
        overview.entry_count += 1;

        match entry.kind {
            SessionEntryKind::Message { message } => {
                if let Some((role, text)) = extract_text_from_message(&message) {
                    if role == "user" && overview.first_prompt.is_none() {
                        overview.first_prompt = Some(truncate_chars(&text, 160));
                    }
                    records.push(ParsedSessionRecord {
                        session_id: overview.session_id.clone(),
                        entry_id: entry.id,
                        role: role.to_string(),
                        timestamp: entry.timestamp,
                        text,
                    });
                }
            }
            SessionEntryKind::Compaction { summary, .. } => {
                if !summary.trim().is_empty() {
                    records.push(ParsedSessionRecord {
                        session_id: overview.session_id.clone(),
                        entry_id: entry.id,
                        role: "compaction".to_string(),
                        timestamp: entry.timestamp,
                        text: summary,
                    });
                }
            }
            SessionEntryKind::BranchSummary { summary, .. } => {
                if !summary.trim().is_empty() {
                    records.push(ParsedSessionRecord {
                        session_id: overview.session_id.clone(),
                        entry_id: entry.id,
                        role: "branch_summary".to_string(),
                        timestamp: entry.timestamp,
                        text: summary,
                    });
                }
            }
            SessionEntryKind::SessionInfo { name } => {
                if let Some(n) = name.filter(|s| !s.trim().is_empty()) {
                    overview.title = Some(n.clone());
                    records.push(ParsedSessionRecord {
                        session_id: overview.session_id.clone(),
                        entry_id: entry.id,
                        role: "session_info".to_string(),
                        timestamp: entry.timestamp,
                        text: n,
                    });
                }
            }
            _ => {}
        }
    }

    (overview, records)
}

fn execute_browse(
    cwd: &Path,
    active_session_dir: Option<&Path>,
    limit: usize,
    offset: usize,
    cancel: &CancellationToken,
) -> Result<AgentToolResult, String> {
    let files = list_safe_session_files(cwd, active_session_dir, cancel)?;
    let total = files.len();
    let page: Vec<&SafeSessionFile> = files.iter().skip(offset).take(limit).collect();
    let mut budget = 0usize;
    let mut rows = Vec::with_capacity(page.len());
    for sf in page {
        if cancel.is_cancelled() {
            return Err("Operation cancelled".to_string());
        }
        let (overview, _) = parse_session_file(sf, &mut budget);
        rows.push(overview);
    }

    if rows.is_empty() {
        return Ok(AgentToolResult::text("No saved sessions found for this workspace."));
    }

    let mut out = format!(
        "Showing {} session(s) (offset={}, total={}):\n",
        rows.len(),
        offset,
        total
    );
    let mut details_rows = Vec::with_capacity(rows.len());
    for row in &rows {
        let label = row
            .title
            .as_deref()
            .or(row.first_prompt.as_deref())
            .unwrap_or("(no prompt text)");
        let label_clean = label.replace(['\r', '\n'], " ");
        out.push_str(&format!(
            "- {} | ts={} | entries={} | {}\n",
            row.session_id, row.timestamp, row.entry_count, label_clean
        ));
        details_rows.push(json!({
            "session_id": row.session_id,
            "timestamp": row.timestamp,
            "entry_count": row.entry_count,
            "title": row.title,
            "first_prompt": row.first_prompt,
        }));
    }

    let mut res = AgentToolResult::text(out.trim_end().to_string());
    res.details = Some(json!({
        "mode": "browse",
        "total": total,
        "offset": offset,
        "sessions": details_rows,
    }));
    Ok(res)
}

fn execute_read(
    cwd: &Path,
    active_session_dir: Option<&Path>,
    session_id: &str,
    limit: usize,
    offset: usize,
    cancel: &CancellationToken,
) -> Result<AgentToolResult, String> {
    let files = list_safe_session_files(cwd, active_session_dir, cancel)?;
    let sf = resolve_safe_session(&files, session_id)
        .ok_or_else(|| format!("Session '{session_id}' not found in workspace session store"))?;
    if cancel.is_cancelled() {
        return Err("Operation cancelled".to_string());
    }
    let mut budget = 0usize;
    let (overview, records) = parse_session_file(sf, &mut budget);
    let total = records.len();

    let mut out = format!(
        "Session {} (entries={}, offset={}, limit={}):\n",
        overview.session_id, total, offset, limit
    );
    let mut rendered_chars = out.len();
    let mut returned = Vec::new();

    for rec in records.into_iter().skip(offset).take(limit) {
        let snippet = truncate_chars(&rec.text, MAX_READ_ENTRY_CHARS);
        let chunk = format!("\n[{}] ({}) {}\n{}\n", rec.entry_id, rec.role, rec.timestamp, snippet);
        if rendered_chars + chunk.len() > MAX_READ_TOTAL_CHARS && !returned.is_empty() {
            break;
        }
        rendered_chars += chunk.len();
        out.push_str(&chunk);
        returned.push(json!({
            "entry_id": rec.entry_id,
            "role": rec.role,
            "timestamp": rec.timestamp,
            "text": snippet,
        }));
    }

    let mut res = AgentToolResult::text(out.trim_end().to_string());
    res.details = Some(json!({
        "mode": "read",
        "session_id": overview.session_id,
        "total_entries": total,
        "offset": offset,
        "entries": returned,
    }));
    Ok(res)
}

fn execute_search(
    cwd: &Path,
    active_session_dir: Option<&Path>,
    query: &str,
    session_filter: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<AgentToolResult, String> {
    let files = list_safe_session_files(cwd, active_session_dir, cancel)?;
    let target_files: Vec<&SafeSessionFile> = if let Some(filter_id) = session_filter {
        let sf = resolve_safe_session(&files, filter_id)
            .ok_or_else(|| format!("Session '{filter_id}' not found in workspace session store"))?;
        vec![sf]
    } else {
        files.iter().collect()
    };

    let mut budget = 0usize;
    let mut records = Vec::new();
    for sf in target_files {
        if cancel.is_cancelled() {
            return Err("Operation cancelled".to_string());
        }
        if budget >= MAX_TOTAL_BYTES {
            break;
        }
        let (_, recs) = parse_session_file(sf, &mut budget);
        records.extend(recs);
    }

    if records.is_empty() {
        return Ok(AgentToolResult::text("No searchable session entries found."));
    }

    let texts: Vec<&str> = records.iter().map(|r| r.text.as_str()).collect();
    let index = Bm25Index::from_texts(&texts);
    let hits = index.search(query, limit);

    if hits.is_empty() {
        return Ok(AgentToolResult::text(format!(
            "No session matches found for query '{query}'."
        )));
    }

    let mut out = format!("Top {} session match(es) for '{query}':\n", hits.len());
    let mut details_hits = Vec::with_capacity(hits.len());
    for (idx, score) in hits {
        let rec = &records[idx];
        let snippet = truncate_chars(&rec.text, MAX_SNIPPET_CHARS).replace(['\r', '\n'], " ");
        out.push_str(&format!(
            "\n- session={} entry={} role={} score={score:.2}\n  {snippet}\n",
            rec.session_id, rec.entry_id, rec.role
        ));
        details_hits.push(json!({
            "session_id": rec.session_id,
            "entry_id": rec.entry_id,
            "role": rec.role,
            "timestamp": rec.timestamp,
            "score": score,
            "snippet": snippet,
        }));
    }

    let mut res = AgentToolResult::text(out.trim_end().to_string());
    res.details = Some(json!({
        "mode": "search",
        "query": query,
        "matches": details_hits,
    }));
    Ok(res)
}

#[derive(Debug, Clone)]
struct SpillChunk {
    start_line: usize,
    end_line: usize,
    text: String,
}

fn chunk_spill_text(content: &str) -> Vec<SpillChunk> {
    const MAX_CHUNK_LINES: usize = 25;
    const MAX_CHUNK_CHARS: usize = 1200;

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut start_line = 1usize;
    let mut line_count = 0usize;

    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if line_count == 0 {
            start_line = line_no;
        }
        let is_blank = line.trim().is_empty();
        let would_exceed = line_count >= MAX_CHUNK_LINES
            || (current.len() + line.len() + 1 > MAX_CHUNK_CHARS && !current.is_empty());

        if (is_blank && line_count >= 5) || would_exceed {
            if !current.trim().is_empty() {
                chunks.push(SpillChunk {
                    start_line,
                    end_line: line_no.saturating_sub(1).max(start_line),
                    text: current.trim_end().to_string(),
                });
            }
            current.clear();
            line_count = 0;
            if is_blank {
                continue;
            }
            start_line = line_no;
        }

        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
        line_count += 1;
    }

    if !current.trim().is_empty() {
        let total_lines = content.lines().count().max(start_line);
        chunks.push(SpillChunk {
            start_line,
            end_line: total_lines,
            text: current.trim_end().to_string(),
        });
    }
    chunks
}

fn execute_search_spill(
    spill_file: &str,
    query: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<AgentToolResult, String> {
    if cancel.is_cancelled() {
        return Err("Operation cancelled".to_string());
    }
    let trimmed = spill_file.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("Invalid 'spill_file' parameter: expected a non-empty file name or path".to_string());
    }

    let spill_root = mehh_tools::web::output::spill_dir();
    if crate::skills::is_link_entry(&spill_root) {
        return Err("Refusing symlinked web fetch spill directory".to_string());
    }
    let canon_root = std::fs::canonicalize(&spill_root)
        .map_err(|_| "Web fetch spill directory does not exist yet".to_string())?;
    if !canon_root.is_dir() {
        return Err("Invalid web fetch spill directory".to_string());
    }

    let candidate = if !trimmed.contains(['/', '\\']) {
        if trimmed == "." || trimmed == ".." {
            return Err("Invalid 'spill_file' parameter".to_string());
        }
        canon_root.join(trimmed)
    } else {
        PathBuf::from(trimmed)
    };

    if crate::skills::is_link_entry(&candidate) {
        return Err(format!(
            "Spill file '{trimmed}' does not exist or is a link entry"
        ));
    }
    let canon_file = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("Failed resolving spill file '{trimmed}': {e}"))?;
    if !canon_file.is_file() || canon_file.parent() != Some(canon_root.as_path()) {
        return Err(format!(
            "Refusing spill file outside canonical spill directory: '{trimmed}'"
        ));
    }

    let file = File::open(&canon_file)
        .map_err(|e| format!("Failed opening spill file '{}': {e}", canon_file.display()))?;
    let mut buf = Vec::new();
    file.take((MAX_SPILL_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed reading spill file: {e}"))?;
    if buf.len() > MAX_SPILL_BYTES {
        buf.truncate(MAX_SPILL_BYTES);
    }
    let content = String::from_utf8_lossy(&buf);

    let chunks = chunk_spill_text(&content);
    if chunks.is_empty() {
        return Ok(AgentToolResult::text("Spill file is empty."));
    }

    let texts: Vec<&str> = chunks.iter().map(|c| c.text.as_str()).collect();
    let index = Bm25Index::from_texts(&texts);
    let hits = index.search(query, limit);
    if hits.is_empty() {
        return Ok(AgentToolResult::text(format!(
            "No passages matched '{query}' in spill file '{}'.",
            canon_file
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(trimmed)
        )));
    }

    let file_label = canon_file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed);
    let mut out = format!(
        "Top {} passage(s) from spill file '{file_label}' for '{query}':\n",
        hits.len()
    );
    let mut details_hits = Vec::with_capacity(hits.len());
    for (idx, score) in hits {
        let ch = &chunks[idx];
        out.push_str(&format!(
            "\n[lines {}-{} | score={score:.2}]\n{}\n",
            ch.start_line, ch.end_line, ch.text
        ));
        details_hits.push(json!({
            "start_line": ch.start_line,
            "end_line": ch.end_line,
            "score": score,
            "text": ch.text,
        }));
    }

    let mut res = AgentToolResult::text(out.trim_end().to_string());
    res.details = Some(json!({
        "mode": "search_spill",
        "spill_file": file_label,
        "query": query,
        "matches": details_hits,
    }));
    Ok(res)
}

#[async_trait]
impl AgentTool for SessionSearchTool {
    fn name(&self) -> &str {
        "session_search"
    }

    fn description(&self) -> &str {
        "Search or inspect prior workspace sessions (`search`, `browse`, `read`) and BM25-search spilled `web_fetch` output files (`search_spill`)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["search", "browse", "read", "search_spill"],
                    "description": "Operation mode: 'search' (BM25 over workspace session transcripts), 'browse' (list recent sessions), 'read' (read entries of one session_id), or 'search_spill' (BM25 over a web_fetch spill file)."
                },
                "query": {
                    "type": "string",
                    "description": "BM25 search query (required for 'search' and 'search_spill')."
                },
                "session_id": {
                    "type": "string",
                    "description": "Session identifier (required for 'read'; optional filter for 'search')."
                },
                "spill_file": {
                    "type": "string",
                    "description": "Spill file name or path inside web_fetch spill_dir() (required for 'search_spill')."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 50,
                    "description": "Maximum results/entries to return (default 10, max 50)."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Pagination offset for 'browse' or 'read' (default 0)."
                }
            },
            "required": ["mode"]
        })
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
        params: Map<String, Value>,
        cancel: CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancel.is_cancelled() {
            return Err("Operation cancelled".to_string());
        }
        let mode = params
            .get("mode")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Missing required 'mode' parameter".to_string())?
            .to_ascii_lowercase();

        let limit = match params.get("limit") {
            None | Some(Value::Null) => 10usize,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| "Invalid 'limit': expected positive integer".to_string())?
                .clamp(1, 50) as usize,
        };
        let offset = match params.get("offset") {
            None | Some(Value::Null) => 0usize,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| "Invalid 'offset': expected non-negative integer".to_string())?
                as usize,
        };

        let cwd = self.cwd.clone();
        let active_dir = mehh_ai::read_recover(&self.session_dir_slot).clone();
        match mode.as_str() {
            "browse" => tokio::task::spawn_blocking(move || {
                execute_browse(&cwd, active_dir.as_deref(), limit, offset, &cancel)
            })
            .await
            .map_err(|e| format!("session_search browse task failed: {e}"))?,
            "read" => {
                let sid = params
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Mode 'read' requires 'session_id'".to_string())?
                    .to_string();
                tokio::task::spawn_blocking(move || {
                    execute_read(&cwd, active_dir.as_deref(), &sid, limit, offset, &cancel)
                })
                .await
                .map_err(|e| format!("session_search read task failed: {e}"))?
            }
            "search" => {
                let query = params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Mode 'search' requires non-empty 'query'".to_string())?
                    .to_string();
                let session_filter = params
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                tokio::task::spawn_blocking(move || {
                    execute_search(
                        &cwd,
                        active_dir.as_deref(),
                        &query,
                        session_filter.as_deref(),
                        limit,
                        &cancel,
                    )
                })
                .await
                .map_err(|e| format!("session_search search task failed: {e}"))?
            }
            "search_spill" => {
                let query = params
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Mode 'search_spill' requires non-empty 'query'".to_string())?
                    .to_string();
                let spill_file = params
                    .get("spill_file")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Mode 'search_spill' requires 'spill_file'".to_string())?
                    .to_string();
                tokio::task::spawn_blocking(move || {
                    execute_search_spill(&spill_file, &query, limit, &cancel)
                })
                .await
                .map_err(|e| format!("session_search search_spill task failed: {e}"))?
            }
            other => Err(format!(
                "Invalid mode '{other}'; expected 'search', 'browse', 'read', or 'search_spill'"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_ai::{
        ImageContent, TextContent, ToolResultContentBlock, ToolResultMessage, UserMessage,
    };

    struct TempFileCleanup(PathBuf);
    impl Drop for TempFileCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn result_text(res: &AgentToolResult) -> String {
        res.content
            .iter()
            .filter_map(|b| match b {
                ToolResultContentBlock::Text(t) => Some(t.text.as_str()),
                ToolResultContentBlock::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn schema_has_no_path_property_and_declares_read_only() {
        let tool = SessionSearchTool::new(PathBuf::from("."));
        assert_eq!(tool.is_read_only(), Some(true));
        let schema = tool.parameters();
        assert!(schema["properties"].get("path").is_none());
    }

    #[tokio::test]
    async fn browse_read_search_and_reject_traversal() {
        let env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("session_search_core");
        let home = dir.path().join("home");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let _home_guard = crate::HomeGuard::enter(&home, &env_lock);

        // Create a sensitive file outside sessions/ to confirm traversal cannot reach it.
        std::fs::create_dir_all(home.join(".mehh").join("agent")).unwrap();
        std::fs::write(home.join(".mehh").join("agent").join("auth.json"), "{\"secret\":1}").unwrap();

        let sdir = crate::session::session_dir_for_cwd(&ws).unwrap();
        std::fs::create_dir_all(&sdir).unwrap();
        let session_path = sdir.join("2026-12-13_sess-alpha.jsonl");
        let header = SessionHeader {
            kind: "session".to_string(),
            version: 3,
            id: "sess-alpha".to_string(),
            timestamp: "2026-12-13T10:00:00.000Z".to_string(),
            cwd: ws.to_string_lossy().to_string(),
            parent_session: None,
        };
        let e1 = SessionEntry {
            id: "e1".to_string(),
            parent_id: None,
            timestamp: "2026-12-13T10:00:01.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Blocks(vec![
                        UserContentBlock::Text(TextContent {
                            text: "Investigate quantum_flux_capacitor retry backoff".to_string(),
                            text_signature: None,
                        }),
                        UserContentBlock::Image(ImageContent {
                            data: "BASE64_SHOULD_BE_IGNORED".to_string(),
                            mime_type: "image/png".to_string(),
                        }),
                    ]),
                    timestamp: 1000,
                }),
            },
        };
        let e2 = SessionEntry {
            id: "e2".to_string(),
            parent_id: Some("e1".to_string()),
            timestamp: "2026-12-13T10:00:02.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::ToolResult(ToolResultMessage {
                    tool_call_id: "tc1".to_string(),
                    tool_name: "read".to_string(),
                    content: vec![
                        ToolResultContentBlock::Text(TextContent {
                            text: "Found backoff_ms = 250 in scheduler".to_string(),
                            text_signature: None,
                        }),
                        ToolResultContentBlock::Image(ImageContent {
                            data: "IMG_PAYLOAD_IGNORED".to_string(),
                            mime_type: "image/png".to_string(),
                        }),
                    ],
                    details: None,
                    is_error: false,
                    timestamp: 1001,
                    duration_ms: None,
                    usage: None,
                }),
            },
        };
        let jsonl = format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(&header).unwrap(),
            serde_json::to_string(&e1).unwrap(),
            serde_json::to_string(&e2).unwrap(),
        );
        std::fs::write(&session_path, jsonl).unwrap();

        let tool = SessionSearchTool::new(ws.clone());

        // Browse
        let mut browse_args = Map::new();
        browse_args.insert("mode".into(), json!("browse"));
        let browse_res = tool
            .execute("b1", browse_args, CancellationToken::new(), None)
            .await
            .expect("browse");
        let browse_txt = result_text(&browse_res);
        assert!(browse_txt.contains("sess-alpha"), "{browse_txt}");

        // Search
        let mut search_args = Map::new();
        search_args.insert("mode".into(), json!("search"));
        search_args.insert("query".into(), json!("quantum_flux_capacitor"));
        let search_res = tool
            .execute("s1", search_args, CancellationToken::new(), None)
            .await
            .expect("search");
        let search_txt = result_text(&search_res);
        assert!(search_txt.contains("sess-alpha"), "{search_txt}");
        assert!(!search_txt.contains("BASE64_SHOULD_BE_IGNORED"));

        // Read ignores images
        let mut read_args = Map::new();
        read_args.insert("mode".into(), json!("read"));
        read_args.insert("session_id".into(), json!("sess-alpha"));
        let read_res = tool
            .execute("r1", read_args, CancellationToken::new(), None)
            .await
            .expect("read");
        let read_txt = result_text(&read_res);
        assert!(read_txt.contains("backoff_ms = 250"), "{read_txt}");
        assert!(!read_txt.contains("IMG_PAYLOAD_IGNORED"));

        // Traversal rejected
        let mut trav_args = Map::new();
        trav_args.insert("mode".into(), json!("read"));
        trav_args.insert("session_id".into(), json!("../../agent/auth"));
        let err = tool
            .execute("t1", trav_args, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("not found"), "{err}");
    }

    #[tokio::test]
    async fn search_spill_finds_passages_in_spill_dir_and_rejects_outside() {
        let dir = crate::TempTestDir::new("session_search_spill");
        let outside_file = dir.path().join("outside.txt");
        std::fs::write(&outside_file, "secret outside spill dir").unwrap();

        let spill_dir = mehh_tools::web::output::spill_dir();
        std::fs::create_dir_all(&spill_dir).unwrap();
        let unique_name = format!("test_spill_{}.txt", std::process::id());
        let spill_path = spill_dir.join(&unique_name);
        let _cleanup = TempFileCleanup(spill_path.clone());

        let mut body = String::new();
        for i in 0..40 {
            body.push_str(&format!("line {i}: generic filler text\n"));
        }
        body.push_str("unique_spill_token_alpha retry jitter configuration\n");
        for i in 41..80 {
            body.push_str(&format!("line {i}: trailing notes\n"));
        }
        std::fs::write(&spill_path, body).unwrap();

        let tool = SessionSearchTool::new(dir.path().to_path_buf());
        let mut args = Map::new();
        args.insert("mode".into(), json!("search_spill"));
        args.insert("spill_file".into(), json!(unique_name));
        args.insert("query".into(), json!("unique_spill_token_alpha jitter"));
        let res = tool
            .execute("sp1", args, CancellationToken::new(), None)
            .await
            .expect("search_spill");
        let text = result_text(&res);
        assert!(text.contains("unique_spill_token_alpha"), "{text}");

        // Reject outside spill_dir()
        let mut bad_args = Map::new();
        bad_args.insert("mode".into(), json!("search_spill"));
        bad_args.insert(
            "spill_file".into(),
            json!(outside_file.to_string_lossy().to_string()),
        );
        bad_args.insert("query".into(), json!("secret"));
        let err = tool
            .execute("sp2", bad_args, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("outside canonical spill directory"), "{err}");
    }

    #[tokio::test]
    async fn active_session_dir_slot_overrides_default_dir_and_cancel_aborts() {
        let dir = crate::TempTestDir::new("session_search_custom_dir");
        let custom_dir = dir.path().join("custom_sessions");
        std::fs::create_dir_all(&custom_dir).unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let header = SessionHeader {
            kind: "session".to_string(),
            version: 3,
            id: "sess-custom".to_string(),
            timestamp: "2026-12-13T10:00:00.000Z".to_string(),
            cwd: ws.to_string_lossy().to_string(),
            parent_session: None,
        };
        let custom_id = header.id.clone();
        let sess_path = custom_dir.join("custom.jsonl");
        let entry = SessionEntry {
            id: "e1".to_string(),
            parent_id: None,
            timestamp: "2026-12-13T10:00:00Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(UserMessage {
                    content: UserContent::Text("custom_session_dir_marker_xyz".to_string()),
                    timestamp: 1000,
                }),
            },
        };
        std::fs::write(
            &sess_path,
            format!(
                "{}\n{}\n",
                serde_json::to_string(&header).unwrap(),
                serde_json::to_string(&entry).unwrap(),
            ),
        )
        .unwrap();

        let slot = Arc::new(RwLock::new(Some(custom_dir.clone())));
        let tool = SessionSearchTool::with_session_dir_slot(ws.clone(), slot);

        let mut browse_args = Map::new();
        browse_args.insert("mode".into(), json!("browse"));
        let res = tool
            .execute("cb1", browse_args, CancellationToken::new(), None)
            .await
            .expect("browse custom dir");
        assert!(result_text(&res).contains(&custom_id));

        let mut search_args = Map::new();
        search_args.insert("mode".into(), json!("search"));
        search_args.insert("query".into(), json!("custom_session_dir_marker_xyz"));
        let res_s = tool
            .execute("cs1", search_args.clone(), CancellationToken::new(), None)
            .await
            .expect("search custom dir");
        assert!(result_text(&res_s).contains(&custom_id));

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let err = tool
            .execute("cc1", search_args, cancelled, None)
            .await
            .unwrap_err();
        assert!(err.to_ascii_lowercase().contains("cancel"), "{err}");
    }

    #[test]
    fn audit_oversized_lines_and_giant_no_newline_line_respect_byte_budgets() {
        let dir = crate::TempTestDir::new("ss_budget");
        let path_many = dir.path().join("many_oversized.jsonl");
        let big_line = "x".repeat(MAX_LINE_BYTES + 1024);
        let mut content = String::new();
        for _ in 0..10 {
            content.push_str(&big_line);
            content.push('\n');
        }
        std::fs::write(&path_many, content).unwrap();

        let sf_many = SafeSessionFile {
            path: path_many,
            session_id: "many".into(),
            stem: "many_oversized".into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            modified: std::time::SystemTime::UNIX_EPOCH,
        };
        let mut budget = 0usize;
        let (_ov, recs) = parse_session_file(&sf_many, &mut budget);
        assert!(recs.is_empty());
        assert_eq!(budget, MAX_FILE_BYTES);

        let path_single = dir.path().join("single_giant.jsonl");
        std::fs::write(&path_single, "y".repeat(MAX_FILE_BYTES + 1024 * 1024)).unwrap();
        let sf_single = SafeSessionFile {
            path: path_single,
            session_id: "single".into(),
            stem: "single_giant".into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            modified: std::time::SystemTime::UNIX_EPOCH,
        };
        let mut budget2 = 0usize;
        let (_ov2, recs2) = parse_session_file(&sf_single, &mut budget2);
        assert!(recs2.is_empty());
        assert_eq!(budget2, MAX_FILE_BYTES);
    }

    #[test]
    fn audit_utf8_bom_header_parsed_in_inspect_header_and_parse_session_file() {
        let dir = crate::TempTestDir::new("ss_bom");
        let path = dir.path().join("bom.jsonl");
        let header_line =
            "\u{feff}{\"type\":\"session\",\"version\":3,\"id\":\"bom-id-1\",\"timestamp\":\"2026-06-01T12:00:00Z\",\"cwd\":\"/tmp\"}\n";
        std::fs::write(&path, header_line).unwrap();
        assert_eq!(
            inspect_header(&path),
            Some(("bom-id-1".to_string(), "2026-06-01T12:00:00Z".to_string()))
        );
        let sf = SafeSessionFile {
            path,
            session_id: "fallback".into(),
            stem: "bom".into(),
            timestamp: String::new(),
            modified: std::time::SystemTime::UNIX_EPOCH,
        };
        let mut budget = 0usize;
        let (ov, _) = parse_session_file(&sf, &mut budget);
        assert_eq!(ov.session_id, "bom-id-1");
        assert_eq!(ov.timestamp, "2026-06-01T12:00:00Z");
    }
}
