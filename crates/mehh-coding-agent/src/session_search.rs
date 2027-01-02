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

const MAX_CACHED_SESSION_FILES: usize = 128;
const MAX_CACHED_SESSION_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHED_CORPUS_INDICES: usize = 8;

type FileCacheKey = (PathBuf, SystemTime, u64);
type CorpusSignature = Vec<FileCacheKey>;
type CachedRecords = Arc<Vec<Arc<ParsedSessionRecord>>>;
type CachedParsedEntry = (SessionOverview, CachedRecords, usize);

#[derive(Default)]
struct SessionSearchCache {
    files: std::collections::HashMap<FileCacheKey, CachedParsedEntry>,
    file_order: std::collections::VecDeque<FileCacheKey>,
    total_file_bytes: usize,
    corpora: std::collections::VecDeque<(CorpusSignature, CachedRecords, Arc<Bm25Index>)>,
}

impl SessionSearchCache {
    fn get_file(&mut self, key: &FileCacheKey) -> Option<CachedParsedEntry> {
        let val = self.files.get(key).cloned()?;
        if let Some(pos) = self.file_order.iter().position(|k| k == key) {
            self.file_order.remove(pos);
            self.file_order.push_back(key.clone());
        }
        Some(val)
    }

    fn get_header_hint(&self, key: &FileCacheKey) -> Option<(String, String)> {
        self.files
            .get(key)
            .map(|(ov, _, _)| (ov.session_id.clone(), ov.timestamp.clone()))
    }

    fn insert_file(&mut self, key: FileCacheKey, val: CachedParsedEntry) {
        let new_bytes = val.2;
        if let Some(prev) = self.files.remove(&key) {
            self.total_file_bytes = self.total_file_bytes.saturating_sub(prev.2);
            if let Some(pos) = self.file_order.iter().position(|k| k == &key) {
                self.file_order.remove(pos);
            }
        }
        while !self.files.is_empty()
            && (self.files.len() >= MAX_CACHED_SESSION_FILES
                || self.total_file_bytes.saturating_add(new_bytes) > MAX_CACHED_SESSION_BYTES)
        {
            let Some(old) = self.file_order.pop_front() else {
                self.files.clear();
                self.total_file_bytes = 0;
                break;
            };
            if let Some(removed) = self.files.remove(&old) {
                self.total_file_bytes = self.total_file_bytes.saturating_sub(removed.2);
            }
        }
        self.file_order.push_back(key.clone());
        self.total_file_bytes = self.total_file_bytes.saturating_add(new_bytes);
        self.files.insert(key, val);
    }

    fn get_corpus(
        &self,
        sig: &CorpusSignature,
    ) -> Option<(CachedRecords, Arc<Bm25Index>)> {
        self.corpora
            .iter()
            .find(|(s, _, _)| s == sig)
            .map(|(_, recs, idx)| (Arc::clone(recs), Arc::clone(idx)))
    }

    fn insert_corpus(
        &mut self,
        sig: CorpusSignature,
        recs: CachedRecords,
        idx: Arc<Bm25Index>,
    ) {
        if let Some(pos) = self.corpora.iter().position(|(s, _, _)| s == &sig) {
            self.corpora.remove(pos);
        } else if self.corpora.len() >= MAX_CACHED_CORPUS_INDICES {
            self.corpora.pop_front();
        }
        self.corpora.push_back((sig, recs, idx));
    }
}

/// Read-only tool for browsing, reading, and BM25-searching past workspace sessions and spill files.
pub struct SessionSearchTool {
    cwd: PathBuf,
    session_dir_slot: Arc<RwLock<Option<PathBuf>>>,
    spill_registry_slot: Arc<RwLock<Option<Arc<mehh_tools::SessionSpillRegistry>>>>,
    cache: Arc<std::sync::Mutex<SessionSearchCache>>,
}

impl SessionSearchTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            session_dir_slot: Arc::new(RwLock::new(None)),
            spill_registry_slot: Arc::new(RwLock::new(None)),
            cache: Arc::new(std::sync::Mutex::new(SessionSearchCache::default())),
        }
    }

    pub fn with_session_dir_slot(
        cwd: PathBuf,
        session_dir_slot: Arc<RwLock<Option<PathBuf>>>,
    ) -> Self {
        Self {
            cwd,
            session_dir_slot,
            spill_registry_slot: Arc::new(RwLock::new(None)),
            cache: Arc::new(std::sync::Mutex::new(SessionSearchCache::default())),
        }
    }

    pub fn with_session_slots(
        cwd: PathBuf,
        session_dir_slot: Arc<RwLock<Option<PathBuf>>>,
        spill_registry_slot: Arc<RwLock<Option<Arc<mehh_tools::SessionSpillRegistry>>>>,
    ) -> Self {
        Self {
            cwd,
            session_dir_slot,
            spill_registry_slot,
            cache: Arc::new(std::sync::Mutex::new(SessionSearchCache::default())),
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
    len: u64,
}

#[derive(Debug, Clone)]
struct ParsedSessionRecord {
    session_id: String,
    entry_id: String,
    role: String,
    timestamp: String,
    text: String,
    index_text: String,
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
    cache: Option<&std::sync::Mutex<SessionSearchCache>>,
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
    let safe_entries = match crate::session::scan_safe_session_jsonl_files(&dir, Some(cancel)) {
        Ok(entries) => entries,
        Err(crate::session::SafeSessionDirError::SymlinkedDir) => {
            return Err("Refusing to read symlinked session directory".to_string());
        }
        Err(crate::session::SafeSessionDirError::Cancelled) => {
            return Err("Operation cancelled".to_string());
        }
        Err(crate::session::SafeSessionDirError::ReadDir(e)) => {
            return Err(format!("Failed reading session directory '{}': {e}", dir.display()));
        }
    };

    let mut files = Vec::with_capacity(safe_entries.len());
    for entry in safe_entries {
        if cancel.is_cancelled() {
            return Err("Operation cancelled".to_string());
        }
        let stem = entry
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if stem.is_empty() {
            continue;
        }
        let cache_key = (entry.canon_path.clone(), entry.modified, entry.len);
        let cached_header = cache.and_then(|c| mehh_ai::lock_recover(c).get_header_hint(&cache_key));
        let (session_id, timestamp) = cached_header
            .or_else(|| inspect_header(&entry.canon_path))
            .unwrap_or_else(|| (stem.clone(), String::new()));
        files.push(SafeSessionFile {
            path: entry.canon_path,
            stem,
            session_id,
            timestamp,
            modified: entry.modified,
            len: entry.len,
        });
    }

    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| a.stem.cmp(&b.stem))
    });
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
) -> Option<(SessionOverview, Vec<ParsedSessionRecord>)> {
    let mut overview = SessionOverview {
        session_id: sf.session_id.clone(),
        timestamp: sf.timestamp.clone(),
        title: None,
        first_prompt: None,
        entry_count: 0,
    };
    let mut records = Vec::new();
    let Ok(file) = File::open(&sf.path) else {
        return None;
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
                        index_text: String::new(),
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
                        index_text: String::new(),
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
                        index_text: String::new(),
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
                        index_text: String::new(),
                    });
                }
            }
            _ => {}
        }
    }

    let title_clean = overview
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    for rec in &mut records {
        rec.index_text = match title_clean {
            Some(title) => format!("[{title} | {} | {}] {}", rec.role, rec.timestamp, rec.text),
            None => format!("[{} | {}] {}", rec.role, rec.timestamp, rec.text),
        };
    }

    Some((overview, records))
}

fn load_session_cached(
    sf: &SafeSessionFile,
    cache: &std::sync::Mutex<SessionSearchCache>,
) -> CachedParsedEntry {
    let key = (sf.path.clone(), sf.modified, sf.len);
    let cached = mehh_ai::lock_recover(cache).get_file(&key);
    if let Some(hit) = cached {
        return hit;
    }
    let mut parsed_bytes = 0usize;
    let Some((overview, records)) = parse_session_file(sf, &mut parsed_bytes) else {
        // Do not cache transient `File::open` failures as permanently empty sessions.
        return (
            SessionOverview {
                session_id: sf.session_id.clone(),
                timestamp: sf.timestamp.clone(),
                title: None,
                first_prompt: None,
                entry_count: 0,
            },
            Arc::new(Vec::new()),
            0,
        );
    };
    let entry: CachedParsedEntry = (
        overview,
        Arc::new(records.into_iter().map(Arc::new).collect()),
        parsed_bytes,
    );
    mehh_ai::lock_recover(cache).insert_file(key, entry.clone());
    entry
}

fn execute_browse(
    cwd: &Path,
    active_session_dir: Option<&Path>,
    cache: &std::sync::Mutex<SessionSearchCache>,
    limit: usize,
    offset: usize,
    cancel: &CancellationToken,
) -> Result<AgentToolResult, String> {
    let files = list_safe_session_files(cwd, active_session_dir, Some(cache), cancel)?;
    let total = files.len();
    let page: Vec<&SafeSessionFile> = files.iter().skip(offset).take(limit).collect();
    let mut rows = Vec::with_capacity(page.len());
    for sf in page {
        if cancel.is_cancelled() {
            return Err("Operation cancelled".to_string());
        }
        let (overview, _, _) = load_session_cached(sf, cache);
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
    cache: &std::sync::Mutex<SessionSearchCache>,
    session_id: &str,
    limit: usize,
    offset: usize,
    cancel: &CancellationToken,
) -> Result<AgentToolResult, String> {
    let files = list_safe_session_files(cwd, active_session_dir, Some(cache), cancel)?;
    let sf = resolve_safe_session(&files, session_id)
        .ok_or_else(|| format!("Session '{session_id}' not found in workspace session store"))?;
    if cancel.is_cancelled() {
        return Err("Operation cancelled".to_string());
    }
    let (overview, records, _) = load_session_cached(sf, cache);
    let total = records.len();

    let mut out = format!(
        "Session {} (entries={}, offset={}, limit={}):\n",
        overview.session_id, total, offset, limit
    );
    let mut rendered_chars = out.len();
    let mut returned = Vec::new();

    for rec in records.iter().skip(offset).take(limit) {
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
    cache: &std::sync::Mutex<SessionSearchCache>,
    query: &str,
    session_filter: Option<&str>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<AgentToolResult, String> {
    let files = list_safe_session_files(cwd, active_session_dir, Some(cache), cancel)?;
    let (records_arc, index_arc) = if let Some(filter_id) = session_filter {
        let sf = resolve_safe_session(&files, filter_id)
            .ok_or_else(|| format!("Session '{filter_id}' not found in workspace session store"))?;
        if cancel.is_cancelled() {
            return Err("Operation cancelled".to_string());
        }
        let single_sig: CorpusSignature = vec![(sf.path.clone(), sf.modified, sf.len)];
        let single_cached = mehh_ai::lock_recover(cache).get_corpus(&single_sig);
        if let Some((cached_recs, cached_idx)) = single_cached {
            (cached_recs, cached_idx)
        } else {
            let (_ov, recs, _) = load_session_cached(sf, cache);
            if recs.is_empty() {
                return Ok(AgentToolResult::text("No searchable session entries found."));
            }
            let texts: Vec<&str> = recs.iter().map(|r| r.index_text.as_str()).collect();
            let idx = Arc::new(Bm25Index::from_texts(&texts));
            mehh_ai::lock_recover(cache).insert_corpus(
                single_sig,
                Arc::clone(&recs),
                Arc::clone(&idx),
            );
            (recs, idx)
        }
    } else {
        let corpus_files: &[SafeSessionFile] = &files[..files.len().min(MAX_SESSION_FILES)];
        let corpus_sig: CorpusSignature = corpus_files
            .iter()
            .map(|sf| (sf.path.clone(), sf.modified, sf.len))
            .collect();
        let corpus_cached = mehh_ai::lock_recover(cache).get_corpus(&corpus_sig);
        if let Some((cached_recs, cached_idx)) = corpus_cached {
            (cached_recs, cached_idx)
        } else {
            let mut budget = 0usize;
            let mut records = Vec::new();
            for sf in corpus_files {
                if cancel.is_cancelled() {
                    return Err("Operation cancelled".to_string());
                }
                if budget >= MAX_TOTAL_BYTES {
                    break;
                }
                let (_ov, recs, parsed_bytes) = load_session_cached(sf, cache);
                budget = budget.saturating_add(parsed_bytes);
                records.extend(recs.iter().cloned());
            }
            if records.is_empty() {
                return Ok(AgentToolResult::text("No searchable session entries found."));
            }
            let texts: Vec<&str> = records.iter().map(|r| r.index_text.as_str()).collect();
            let idx = Arc::new(Bm25Index::from_texts(&texts));
            let recs_arc = Arc::new(records);
            mehh_ai::lock_recover(cache).insert_corpus(
                corpus_sig,
                Arc::clone(&recs_arc),
                Arc::clone(&idx),
            );
            (recs_arc, idx)
        }
    };

    if records_arc.is_empty() {
        return Ok(AgentToolResult::text("No searchable session entries found."));
    }

    let hits = index_arc.search(query, limit);
    if hits.is_empty() {
        return Ok(AgentToolResult::text(format!(
            "No session matches found for query '{query}'."
        )));
    }

    let mut out = format!("Top {} session match(es) for '{query}':\n", hits.len());
    let mut details_hits = Vec::with_capacity(hits.len());
    for (idx, score) in hits {
        let rec = &records_arc[idx];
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

fn parse_spill_fence_open(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == ch as u8).count();
    if count < 3 {
        return None;
    }
    if ch == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((ch, count))
}

fn parse_spill_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with('#') {
        return None;
    }
    let level = trimmed.bytes().take_while(|&b| b == b'#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let after = &trimmed[level..];
    if !after.is_empty() && !after.starts_with(char::is_whitespace) {
        return None;
    }
    let title = after.trim();
    (!title.is_empty()).then_some((level, title))
}

fn format_spill_chunk_text(chunk_heading: Option<&str>, raw_body: &str) -> String {
    let body = raw_body.trim_end();
    if let Some(h) = chunk_heading {
        if !h.is_empty() {
            return format!("[Section: {h}]\n{body}");
        }
    }
    body.to_string()
}

fn chunk_spill_text(content: &str) -> Vec<SpillChunk> {
    const MAX_CHUNK_LINES: usize = 25;
    const MAX_CHUNK_CHARS: usize = 1200;

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut start_line = 1usize;
    let mut line_count = 0usize;
    let mut heading_stack: Vec<(usize, String)> = Vec::new();
    let mut chunk_heading: Option<String> = None;
    let mut in_fence: Option<(char, usize)> = None;

    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let is_blank = line.trim().is_empty();
        let would_exceed = line_count >= MAX_CHUNK_LINES
            || (current.len() + line.len() + 1 > MAX_CHUNK_CHARS && !current.is_empty());

        if (is_blank && line_count >= 5) || would_exceed {
            if !current.trim().is_empty() {
                chunks.push(SpillChunk {
                    start_line,
                    end_line: line_no.saturating_sub(1).max(start_line),
                    text: format_spill_chunk_text(chunk_heading.as_deref(), &current),
                });
            }
            current.clear();
            line_count = 0;
            chunk_heading = None;
            if is_blank {
                continue;
            }
        }

        if line_count == 0 && !is_blank {
            start_line = line_no;
            chunk_heading = (!heading_stack.is_empty()).then(|| {
                heading_stack
                    .iter()
                    .map(|(_, t)| t.as_str())
                    .collect::<Vec<_>>()
                    .join(" > ")
            });
        }

        if let Some((fch, flen)) = in_fence {
            let trimmed = line.trim();
            if trimmed.len() >= flen && trimmed.bytes().all(|b| b == fch as u8) {
                in_fence = None;
            }
        } else if let Some(fence) = parse_spill_fence_open(line) {
            in_fence = Some(fence);
        } else if let Some((level, title)) = parse_spill_heading(line) {
            heading_stack.retain(|(lvl, _)| *lvl < level);
            heading_stack.push((level, title.to_string()));
        }

        if line_count == 0 && is_blank {
            continue;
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
            text: format_spill_chunk_text(chunk_heading.as_deref(), &current),
        });
    }
    chunks
}

fn execute_search_spill(
    spill_file: &str,
    query: &str,
    limit: usize,
    cwd: &Path,
    spill_registry: Option<&mehh_tools::SessionSpillRegistry>,
    cancel: &CancellationToken,
) -> Result<AgentToolResult, String> {
    if cancel.is_cancelled() {
        return Err("Operation cancelled".to_string());
    }
    let trimmed = spill_file.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("Invalid 'spill_file' parameter: expected a non-empty file name or path".to_string());
    }

    let (file_label, buf) = if mehh_tools::session_spill::looks_like_shell_spill_target(trimmed) {
        let reg = spill_registry.ok_or_else(|| {
            "Refusing shell spill lookup: no active session spill registry".to_string()
        })?;
        let candidate = if !trimmed.contains(['/', '\\']) {
            if !mehh_tools::session_spill::is_valid_shell_spill_filename(trimmed) {
                return Err("Invalid shell 'spill_file' parameter".to_string());
            }
            reg.session_dir().join(trimmed)
        } else {
            PathBuf::from(trimmed)
        };
        let bytes = reg
            .read_owned(&candidate, cwd)
            .map_err(|e| format!("Refusing shell spill file: {e}"))?;
        let label = candidate
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(trimmed)
            .to_string();
        (label, bytes)
    } else {
        let spill_root = mehh_tools::web::output::spill_dir();
        let root_meta = match std::fs::symlink_metadata(&spill_root) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err("Web fetch spill directory does not exist yet".to_string());
            }
            Err(err) => {
                return Err(format!(
                    "Failed to inspect web fetch spill directory '{}': {err}",
                    spill_root.display()
                ));
            }
        };
        if crate::skills::is_link_metadata(&root_meta) {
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

        #[cfg(windows)]
        let file = {
            let file = mehh_sandbox::open_file_nofollow_read(&canon_file)
                .map_err(|e| format!("Failed opening spill file '{}': {e}", canon_file.display()))?;
            mehh_sandbox::verify_private_file_handle(&file)
                .map_err(|e| format!("Refusing spill file '{}': {e}", canon_file.display()))?;
            file
        };
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(mehh_sandbox::o_nofollow_flag())
                .open(&canon_file)
                .map_err(|e| format!("Failed opening spill file '{}': {e}", canon_file.display()))?;
            mehh_sandbox::verify_private_file_handle(&file)
                .map_err(|e| format!("Refusing spill file '{}': {e}", canon_file.display()))?;
            file
        };
        #[cfg(not(any(unix, windows)))]
        let file = File::open(&canon_file)
            .map_err(|e| format!("Failed opening spill file '{}': {e}", canon_file.display()))?;
        let mut buf = Vec::new();
        file.take((MAX_SPILL_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed reading spill file: {e}"))?;
        if buf.len() > MAX_SPILL_BYTES {
            buf.truncate(MAX_SPILL_BYTES);
        }
        let label = canon_file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(trimmed)
            .to_string();
        (label, buf)
    };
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
            "No passages matched '{query}' in spill file '{file_label}'."
        )));
    }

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
        "Search or inspect prior workspace sessions (`search`, `browse`, `read`) and BM25-search spilled web_fetch / shell output files (`search_spill`)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["search", "browse", "read", "search_spill"],
                    "description": "Operation mode: 'search' (BM25 over workspace session transcripts), 'browse' (list recent sessions), 'read' (read entries of one session_id), or 'search_spill' (BM25 over web_fetch / shell output files)."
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
                    "description": "Spill file name or path inside web_fetch spill_dir() or active session shell spill dir (required for 'search_spill')."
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
        let cache = std::sync::Arc::clone(&self.cache);
        match mode.as_str() {
            "browse" => tokio::task::spawn_blocking(move || {
                execute_browse(&cwd, active_dir.as_deref(), &cache, limit, offset, &cancel)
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
                    execute_read(
                        &cwd,
                        active_dir.as_deref(),
                        &cache,
                        &sid,
                        limit,
                        offset,
                        &cancel,
                    )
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
                        &cache,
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
                let spill_reg = mehh_ai::read_recover(&self.spill_registry_slot).clone();
                tokio::task::spawn_blocking(move || {
                    execute_search_spill(
                        &spill_file,
                        &query,
                        limit,
                        &cwd,
                        spill_reg.as_deref(),
                        &cancel,
                    )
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
        let env_lock = crate::ENV_MUTEX.lock().await;
        let dir = crate::TempTestDir::new("session_search_spill");
        let _home_guard = crate::HomeGuard::enter(dir.path(), &env_lock);
        let outside_file = dir.path().join("outside.txt");
        std::fs::write(&outside_file, "secret outside spill dir").unwrap();

        let _spill_root = mehh_test_support::EnvVarGuard::set(
            if cfg!(windows) { "LOCALAPPDATA" } else { "XDG_RUNTIME_DIR" },
            dir.path().to_str().unwrap(),
        );
        let spill_dir = mehh_tools::web::output::spill_dir();
        mehh_ai::oauth::create_private_dir_all(&spill_dir).unwrap();
        let unique_name = format!("test_spill_{}.txt", std::process::id());
        let spill_path = spill_dir.join(&unique_name);

        let mut body = String::new();
        for i in 0..40 {
            body.push_str(&format!("line {i}: generic filler text\n"));
        }
        body.push_str("unique_spill_token_alpha retry jitter configuration\n");
        for i in 41..80 {
            body.push_str(&format!("line {i}: trailing notes\n"));
        }
        let mut file = mehh_sandbox::create_restricted_file(&spill_path).unwrap();
        let _cleanup = TempFileCleanup(spill_path);
        std::io::Write::write_all(&mut file, body.as_bytes()).unwrap();
        drop(file);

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
            len: 0,
            modified: std::time::SystemTime::UNIX_EPOCH,
        };
        let mut budget = 0usize;
        let (_ov, recs) = parse_session_file(&sf_many, &mut budget).unwrap();
        assert!(recs.is_empty());
        assert_eq!(budget, MAX_FILE_BYTES);

        let path_single = dir.path().join("single_giant.jsonl");
        std::fs::write(&path_single, "y".repeat(MAX_FILE_BYTES + 1024 * 1024)).unwrap();
        let sf_single = SafeSessionFile {
            path: path_single,
            session_id: "single".into(),
            stem: "single_giant".into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            len: 0,
            modified: std::time::SystemTime::UNIX_EPOCH,
        };
        let mut budget2 = 0usize;
        let (_ov2, recs2) = parse_session_file(&sf_single, &mut budget2).unwrap();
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
            len: 0,
            modified: std::time::SystemTime::UNIX_EPOCH,
        };
        let mut budget = 0usize;
        let (ov, _) = parse_session_file(&sf, &mut budget).unwrap();
        assert_eq!(ov.session_id, "bom-id-1");
        assert_eq!(ov.timestamp, "2026-06-01T12:00:00Z");
    }

    #[tokio::test]
    async fn browse_and_read_resolve_sessions_older_than_top_64_and_cache_bm25_by_mtime() {
        let dir = crate::TempTestDir::new("ss_older_than_64");
        let custom_dir = dir.path().join("custom_sessions");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&custom_dir).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let write_sess = |idx: usize, marker: &str, mtime_offset_secs: u64| {
            let sid = format!("s_{idx:02}");
            let h = idx / 60;
            let m = idx % 60;
            let header = SessionHeader {
                kind: "session".to_string(),
                version: 3,
                id: sid.clone(),
                timestamp: format!("2026-01-01T{h:02}:{m:02}:00Z"),
                cwd: ws.to_string_lossy().to_string(),
                parent_session: None,
            };
            let entry = SessionEntry {
                id: format!("e_{idx:02}"),
                parent_id: None,
                timestamp: format!("2026-01-01T{h:02}:{m:02}:01Z"),
                kind: SessionEntryKind::Message {
                    message: Message::User(UserMessage {
                        content: UserContent::Text(marker.to_string()),
                        timestamp: (idx as i64) + 1000,
                    }),
                },
            };
            let p = custom_dir.join(format!("{sid}.jsonl"));
            std::fs::write(
                &p,
                format!(
                    "{}\n{}\n",
                    serde_json::to_string(&header).unwrap(),
                    serde_json::to_string(&entry).unwrap(),
                ),
            )
            .unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + mtime_offset_secs);
            f.set_modified(t).unwrap();
        };

        for idx in 0..68usize {
            write_sess(idx, &format!("unique_token_sess_{idx:02}"), (idx as u64) * 60);
        }

        let slot = Arc::new(RwLock::new(Some(custom_dir.clone())));
        let tool = SessionSearchTool::with_session_dir_slot(ws.clone(), slot);

        // 1. browse(limit=10, offset=0) reports untruncated total == 68
        let mut browse_0 = Map::new();
        browse_0.insert("mode".into(), json!("browse"));
        browse_0.insert("limit".into(), json!(10));
        browse_0.insert("offset".into(), json!(0));
        let res_0 = tool
            .execute("b0", browse_0, CancellationToken::new(), None)
            .await
            .unwrap();
        assert_eq!(res_0.details.as_ref().unwrap()["total"], json!(68));

        // 2. browse(limit=10, offset=64) reaches sessions older than top 64 (s_00..s_03)
        let mut browse_tail = Map::new();
        browse_tail.insert("mode".into(), json!("browse"));
        browse_tail.insert("limit".into(), json!(10));
        browse_tail.insert("offset".into(), json!(64));
        let res_tail = tool
            .execute("b64", browse_tail, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(
            result_text(&res_tail).contains("s_00"),
            "browse past top 64 must include s_00: {}",
            result_text(&res_tail)
        );

        // 3. read resolves s_00 even though it is rank 67
        let mut read_old = Map::new();
        read_old.insert("mode".into(), json!("read"));
        read_old.insert("session_id".into(), json!("s_00"));
        let res_read = tool
            .execute("r0", read_old, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(result_text(&res_read).contains("unique_token_sess_00"));

        // 4. session-filtered search resolves s_00
        let mut search_old = Map::new();
        search_old.insert("mode".into(), json!("search"));
        search_old.insert("session_id".into(), json!("s_00"));
        search_old.insert("query".into(), json!("unique_token_sess_00"));
        let res_s_old = tool
            .execute("so", search_old, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(result_text(&res_s_old).contains("unique_token_sess_00"));

        // 5. Full-corpus search hits cache and invalidates when mtime/len changes
        let mut search_all = Map::new();
        search_all.insert("mode".into(), json!("search"));
        search_all.insert("query".into(), json!("unique_token_sess_67"));
        let res_s1 = tool
            .execute("sa1", search_all, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(result_text(&res_s1).contains("s_67"));

        write_sess(67, "updated_marker_omega_999 extra_padding_len", 67 * 60 + 120);
        let mut search_updated = Map::new();
        search_updated.insert("mode".into(), json!("search"));
        search_updated.insert("query".into(), json!("updated_marker_omega_999"));
        let res_s2 = tool
            .execute("sa2", search_updated, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(
            result_text(&res_s2).contains("updated_marker_omega_999"),
            "cache must invalidate when file mtime/len changes: {}",
            result_text(&res_s2)
        );
    }

    #[tokio::test]
    async fn session_search_indexes_role_title_and_spill_heading_context() {
        let dir = crate::TempTestDir::new("ss_ctx_headers");
        let custom_dir = dir.path().join("sessions");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&custom_dir).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let header = SessionHeader {
            kind: "session".to_string(),
            version: 3,
            id: "ctx-sess-1".to_string(),
            timestamp: "2026-12-15T10:00:00Z".to_string(),
            cwd: ws.to_string_lossy().to_string(),
            parent_session: None,
        };
        let msg_entry = SessionEntry {
            id: "m1".to_string(),
            parent_id: None,
            timestamp: "2026-12-15T10:01:00Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(mehh_ai::AssistantMessage {
                    content: vec![mehh_ai::AssistantContentBlock::Text(mehh_ai::TextContent {
                        text: "Use PKCE verifier rotation during refresh.".to_string(),
                        text_signature: None,
                    })],
                    api: "faux".to_string(),
                    provider: "faux".to_string(),
                    model: "faux".to_string(),
                    response_id: None,
                    usage: mehh_ai::Usage::default(),
                    stop_reason: mehh_ai::StopReason::Stop,
                    error_message: None,
                    timestamp: 1001,
                }),
            },
        };
        // Late SessionInfo sets the session title after the assistant message.
        let info_entry = SessionEntry {
            id: "i1".to_string(),
            parent_id: Some("m1".to_string()),
            timestamp: "2026-12-15T10:02:00Z".to_string(),
            kind: SessionEntryKind::SessionInfo {
                name: Some("OAuth Architecture Audit".to_string()),
            },
        };
        let p = custom_dir.join("ctx.jsonl");
        std::fs::write(
            &p,
            format!(
                "{}\n{}\n{}\n",
                serde_json::to_string(&header).unwrap(),
                serde_json::to_string(&msg_entry).unwrap(),
                serde_json::to_string(&info_entry).unwrap(),
            ),
        )
        .unwrap();

        let slot = Arc::new(RwLock::new(Some(custom_dir)));
        let tool = SessionSearchTool::with_session_dir_slot(ws, slot);
        let mut args = Map::new();
        args.insert("mode".into(), json!("search"));
        // Query terms match session title + role ("Architecture assistant") plus body ("PKCE")
        args.insert("query".into(), json!("Architecture assistant PKCE"));
        let res = tool
            .execute("ctx1", args, CancellationToken::new(), None)
            .await
            .expect("contextual session search");
        let details = res.details.as_ref().unwrap();
        let matches = details["matches"].as_array().unwrap();
        assert_eq!(matches[0]["entry_id"], json!("m1"), "{details:?}");
        assert_eq!(
            matches[0]["snippet"],
            json!("Use PKCE verifier rotation during refresh."),
            "snippet must stay clean rec.text without index header"
        );

        // Spill chunking propagates nearest markdown heading stack to continuation chunks.
        let mut md = String::from("# Security\n\n## Auth\n\n### OAuth Tokens\n\n");
        for i in 1..=35 {
            md.push_str(&format!("detail line {i} explaining rotation\n"));
        }
        let chunks = chunk_spill_text(&md);
        assert!(chunks.len() >= 2, "expected multiple spill chunks: {chunks:?}");
        assert!(
            chunks[1].text.contains("Security > Auth > OAuth Tokens"),
            "continuation chunk must inherit heading context, got:\n{}",
            chunks[1].text
        );
    }

    #[test]
    fn session_search_cache_evicts_lru_on_byte_cap_and_shares_record_arcs() {
        let mk_entry = |id: &str, parsed_bytes: usize| -> CachedParsedEntry {
            let ov = SessionOverview {
                session_id: id.to_string(),
                timestamp: "2026-01-01T00:00:00Z".to_string(),
                title: None,
                first_prompt: None,
                entry_count: 1,
            };
            let rec = Arc::new(ParsedSessionRecord {
                session_id: id.to_string(),
                entry_id: "e1".to_string(),
                role: "user".to_string(),
                timestamp: "2026-01-01T00:00:01Z".to_string(),
                text: format!("body for {id}"),
                index_text: format!("[user | 2026-01-01T00:00:01Z] body for {id}"),
            });
            (ov, Arc::new(vec![rec]), parsed_bytes)
        };
        let key = |name: &str| (PathBuf::from(name), SystemTime::UNIX_EPOCH, 1u64);
        let mib = 1024 * 1024;

        let mut cache = SessionSearchCache::default();
        let ka = key("a.jsonl");
        let kb = key("b.jsonl");
        let kc = key("c.jsonl");
        let kd = key("d.jsonl");

        cache.insert_file(ka.clone(), mk_entry("a", 30 * mib));
        cache.insert_file(kb.clone(), mk_entry("b", 30 * mib));
        assert_eq!(cache.total_file_bytes, 60 * mib);

        // Touch `a` so `b` becomes LRU; inserting 10 MiB exceeds 64 MiB and evicts `b`.
        let (_, recs_a, _) = cache.get_file(&ka).expect("a cached");
        cache.insert_file(kc.clone(), mk_entry("c", 10 * mib));
        assert!(cache.files.contains_key(&ka), "MRU entry a must remain");
        assert!(!cache.files.contains_key(&kb), "LRU entry b must be evicted");
        assert!(cache.files.contains_key(&kc), "new entry c must be cached");
        assert_eq!(cache.total_file_bytes, 40 * mib);

        // A single entry exceeding the cap is still allowed after evicting existing entries.
        cache.insert_file(kd.clone(), mk_entry("d", 80 * mib));
        assert_eq!(cache.files.len(), 1);
        assert!(cache.files.contains_key(&kd));
        assert_eq!(cache.total_file_bytes, 80 * mib);

        // Replacing an existing key updates total_file_bytes without double-counting.
        cache.insert_file(kd.clone(), mk_entry("d", 5 * mib));
        assert_eq!(cache.files.len(), 1);
        assert_eq!(cache.total_file_bytes, 5 * mib);

        // Corpus cache shares Arc<ParsedSessionRecord> pointers rather than deep-cloning.
        let corpus_recs: CachedRecords = Arc::new(recs_a.iter().cloned().collect());
        let idx = Arc::new(Bm25Index::from_texts(&[recs_a[0].index_text.as_str()]));
        let sig = vec![ka];
        cache.insert_corpus(sig.clone(), Arc::clone(&corpus_recs), idx);
        let (got_recs, _) = cache.get_corpus(&sig).expect("corpus cached");
        assert!(Arc::ptr_eq(&recs_a[0], &got_recs[0]));
    }
}
