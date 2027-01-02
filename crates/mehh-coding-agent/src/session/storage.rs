use anyhow::{anyhow, Context, Result};
use mehh_ai::Message;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::file_lock::with_file_lock as with_session_file_lock;

type PreparedChildSession = (SessionManager, Option<(PathBuf, Vec<u8>)>);

/// Prepared batch of session entries ready for blocking disk persistence and commit.
pub struct PreparedSessionAppend {
    entries: Vec<SessionEntry>,
    disk_plan: Option<SessionDiskWritePlan>,
}

impl PreparedSessionAppend {
    pub(crate) fn entries_is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn has_disk_plan(&self) -> bool {
        self.disk_plan.is_some()
    }

    fn is_append_disk_plan(&self) -> bool {
        self.disk_plan
            .as_ref()
            .is_some_and(|plan| plan.header_persisted)
    }
}

struct SessionDiskWritePlan {
    path: PathBuf,
    header: SessionHeader,
    header_persisted: bool,
    needs_leading_newline: bool,
}

use super::types::{
    now_iso8601, PersistedBranchSelection, SessionEntry, SessionEntryKind, SessionHeader,
    SessionSummary,
};
use super::SessionManager;

fn strip_bom_first_line(line: &str, line_idx: usize) -> &str {
    if line_idx == 0 {
        mehh_ai::strip_utf8_bom(line)
    } else {
        line
    }
}

/// Returns the session directory for a given working directory: `~/.mehh/sessions/<cwd_hash>`.
pub fn session_dir_for_cwd(cwd: &Path) -> Result<PathBuf> {
    let canonical = cwd.canonicalize().ok();
    let norm_cwd = canonical.clone().unwrap_or_else(|| cwd.to_path_buf());
    let norm_lossy = norm_cwd.to_string_lossy();
    let stripped = crate::settings::strip_windows_verbatim_prefix(&norm_lossy);
    // `\` is only a separator on Windows; on Unix it is a valid filename
    // character and conflating it with `/` would collide distinct cwds.
    let norm_cwd_str = if cfg!(windows) {
        stripped.replace('\\', "/")
    } else {
        stripped.into_owned()
    };
    // When canonicalize fails the path keeps the caller's casing, which is
    // unstable on case-insensitive filesystems (Windows/macOS).
    let norm_cwd_str = if canonical.is_none() && cfg!(any(windows, target_os = "macos")) {
        norm_cwd_str.to_ascii_lowercase()
    } else {
        norm_cwd_str
    };

    let hash = mehh_ai::sha256_hex(norm_cwd_str.as_bytes());
    let cwd_hash = &hash[..16];

    let home = crate::user_home_dir()
        .ok_or_else(|| anyhow!("Failed to determine user home directory"))?;

    Ok(home.join(".mehh").join("sessions").join(cwd_hash))
}

/// Lists all sessions for the given working directory, sorted newest timestamp first.
pub fn list_sessions(cwd: &Path) -> Result<Vec<SessionSummary>> {
    let dir = session_dir_for_cwd(cwd)?;
    list_sessions_in_dir(&dir)
}

pub(crate) struct SafeSessionDirEntry {
    pub(crate) path: PathBuf,
    pub(crate) canon_path: PathBuf,
    pub(crate) modified: std::time::SystemTime,
    pub(crate) len: u64,
}

pub(crate) enum SafeSessionDirError {
    SymlinkedDir,
    Cancelled,
    ReadDir(std::io::Error),
}

pub(crate) fn scan_safe_session_jsonl_files(
    dir: &Path,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> std::result::Result<Vec<SafeSessionDirEntry>, SafeSessionDirError> {
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Err(SafeSessionDirError::Cancelled);
    }
    if !dir.exists() {
        return Ok(Vec::new());
    }
    if crate::skills::is_link_entry(dir) {
        return Err(SafeSessionDirError::SymlinkedDir);
    }
    let canon_dir = match std::fs::canonicalize(dir) {
        Ok(d) if d.is_dir() => d,
        _ => return Ok(Vec::new()),
    };
    let read_dir = std::fs::read_dir(&canon_dir).map_err(SafeSessionDirError::ReadDir)?;
    let mut entries = Vec::new();
    for entry_res in read_dir {
        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(SafeSessionDirError::Cancelled);
        }
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = dir.join(entry.file_name());
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if crate::skills::is_link_metadata(&meta) {
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let Ok(canon_path) = std::fs::canonicalize(&path) else {
            continue;
        };
        if canon_path.parent() != Some(canon_dir.as_path()) || !canon_path.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let len = meta.len();
        entries.push(SafeSessionDirEntry {
            path,
            canon_path,
            modified,
            len,
        });
    }
    Ok(entries)
}

/// Exact IDs take priority over prefixes, but legacy duplicate IDs require an explicit path.
pub fn exact_session_path(sessions: &[SessionSummary], id: &str) -> Result<Option<PathBuf>> {
    let mut matches = sessions.iter().filter(|s| s.id.eq_ignore_ascii_case(id));
    let first = matches.next();
    anyhow::ensure!(matches.next().is_none(), "Duplicate session ID '{id}'. Specify the session file path.");
    Ok(first.map(|s| s.path.clone()))
}

fn read_session_header_only(canon_path: &Path, line: &mut String) -> Option<SessionHeader> {
    let file = File::open(canon_path).ok()?;
    let mut reader = BufReader::new(file);
    let mut line_idx = 0usize;
    loop {
        line.clear();
        match reader.read_line(line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        let current_idx = line_idx;
        line_idx += 1;
        let clean = strip_bom_first_line(line, current_idx);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        return serde_json::from_str::<SessionHeader>(trimmed).ok();
    }
}

fn find_exact_session_path_in_dir(dir: &Path, id: &str) -> Result<Option<PathBuf>> {
    let safe_entries = match scan_safe_session_jsonl_files(dir, None) {
        Ok(entries) => entries,
        Err(SafeSessionDirError::SymlinkedDir | SafeSessionDirError::Cancelled) => {
            return Ok(None);
        }
        Err(SafeSessionDirError::ReadDir(err)) => {
            return Err(err).with_context(|| {
                format!("Failed to read session directory: {}", dir.display())
            });
        }
    };
    let mut matched: Option<PathBuf> = None;
    let mut line = String::new();
    for SafeSessionDirEntry { path, canon_path, .. } in safe_entries {
        let Some(header) = read_session_header_only(&canon_path, &mut line) else {
            continue;
        };
        if header.id.eq_ignore_ascii_case(id) {
            anyhow::ensure!(
                matched.is_none(),
                "Duplicate session ID '{id}'. Specify the session file path."
            );
            matched = Some(path);
        }
    }
    Ok(matched)
}

/// Lists all sessions stored directly in `dir`, sorted newest timestamp first.
pub fn list_sessions_in_dir(dir: &Path) -> Result<Vec<SessionSummary>> {
    let safe_entries = match scan_safe_session_jsonl_files(dir, None) {
        Ok(entries) => entries,
        Err(SafeSessionDirError::SymlinkedDir | SafeSessionDirError::Cancelled) => {
            return Ok(Vec::new());
        }
        Err(SafeSessionDirError::ReadDir(err)) => {
            return Err(err).with_context(|| {
                format!("Failed to read session directory: {}", dir.display())
            });
        }
    };

    let mut summaries = Vec::new();
    for SafeSessionDirEntry { path, canon_path, .. } in safe_entries {
        let file = match File::open(&canon_path) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let mut reader = BufReader::with_capacity(64 * 1024, file);

        let mut header: Option<SessionHeader> = None;
        let mut entry_count = 0usize;
        let mut recorded_usd = 0.0_f64;
        let mut first_prompt: Option<String> = None;
        let mut parent_map: HashMap<String, Option<String>> = HashMap::new();
        let mut session_infos: HashMap<String, Option<String>> = HashMap::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut first_user_seen = false;
        let mut last_entry_id: Option<String> = None;
        let mut persisted_leaf_id: Option<String> = None;
        let mut line = String::new();
        let mut line_idx = 0usize;

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            let current_idx = line_idx;
            line_idx += 1;
            let clean = strip_bom_first_line(&line, current_idx);
            let trimmed = clean.trim();
            if trimmed.is_empty() {
                continue;
            }

            if header.is_none() {
                if let Ok(h) = serde_json::from_str::<SessionHeader>(trimmed) {
                    header = Some(h);
                } else {
                    break;
                }
            } else if let Some(sel_leaf) = PersistedBranchSelection::parse(trimmed) {
                persisted_leaf_id = Some(sel_leaf);
            } else if !first_user_seen {
                if let Ok(entry) = serde_json::from_str::<SessionEntry>(trimmed) {
                    // Mirror `load_existing_file`: empty and duplicate ids are
                    // skipped without counting or overwriting earlier state.
                    if entry.id.is_empty() || !seen_ids.insert(entry.id.clone()) {
                        continue;
                    }
                    entry_count += 1;
                    persisted_leaf_id = None;
                    last_entry_id = Some(entry.id.clone());
                    parent_map.insert(entry.id.clone(), entry.parent_id.clone());
                    match &entry.kind {
                        SessionEntryKind::Message { message: Message::Assistant(a) } => {
                            mehh_ai::add_finite_cost(&mut recorded_usd, a.usage.cost.total);
                        }
                        SessionEntryKind::SessionInfo { name } => {
                            let clean_name = super::clean_session_name(name.as_deref());
                            session_infos.insert(entry.id, clean_name);
                        }
                        SessionEntryKind::Message {
                            message: Message::User(u),
                        } => {
                            // Switch to the fast path once a user message has
                            // been seen that cannot yield a later first prompt
                            // (image/block content) or once text was captured.
                            // Empty/whitespace Text keeps full parsing so a
                            // later real prompt is still found.
                            let has_block_content =
                                matches!(u.content, mehh_ai::UserContent::Blocks(_));
                            let txt =
                                crate::todo::strip_working_checklist_display(&u.content.text());
                            let first_line = txt.lines().next().unwrap_or("").trim();
                            if has_block_content || !first_line.is_empty() {
                                first_user_seen = true;
                            }
                            if !first_line.is_empty() {
                                let snippet = if first_line.chars().count() > 80 {
                                    format!(
                                        "{}...",
                                        &first_line[..mehh_ai::byte_index_at_char(first_line, 77)]
                                    )
                                } else {
                                    first_line.to_string()
                                };
                                first_prompt = Some(snippet);
                            }
                        }
                        _ => {}
                    }
                }
            } else if let Some((id, parent_id)) = parse_fast_session_prefix(trimmed) {
                let id_owned = id.to_string();
                if seen_ids.insert(id_owned.clone()) {
                    entry_count += 1;
                    persisted_leaf_id = None;
                    last_entry_id = Some(id_owned.clone());
                    parent_map.insert(id_owned, parent_id.map(str::to_string));
                }
            } else {
                #[derive(serde::Deserialize)]
                struct FastSessionLine<'a> {
                    #[serde(borrow)]
                    id: Option<std::borrow::Cow<'a, str>>,
                    #[serde(borrow, rename = "parentId")]
                    parent_id: Option<std::borrow::Cow<'a, str>>,
                    #[serde(borrow, rename = "type")]
                    kind: Option<std::borrow::Cow<'a, str>>,
                    // A renamed session can contain escaped quotes/backslashes;
                    // serde cannot hand those back as a borrowed &str.
                    name: Option<String>,
                }

                if let Ok(fast) = serde_json::from_str::<FastSessionLine>(trimmed) {
                    if let (Some(id), Some(kind)) = (fast.id, fast.kind) {
                        if !id.is_empty() {
                            let id_owned = id.into_owned();
                            if seen_ids.insert(id_owned.clone()) {
                                entry_count += 1;
                                persisted_leaf_id = None;
                                last_entry_id = Some(id_owned.clone());
                                parent_map.insert(
                                    id_owned.clone(),
                                    fast.parent_id.map(|p| p.into_owned()),
                                );
                                if kind == "message" && line_may_have_cost_key(trimmed) {
                                    // Skip message content, including any large tool payloads.
                                    #[derive(serde::Deserialize)]
                                    struct Row { message: Report }
                                    #[derive(serde::Deserialize)]
                                    struct Report { role: String, usage: ReportUsage }
                                    #[derive(serde::Deserialize)]
                                    struct ReportUsage { cost: Cost }
                                    #[derive(serde::Deserialize)]
                                    struct Cost { total: f64 }
                                    if let Ok(row) = serde_json::from_str::<Row>(trimmed) {
                                        if row.message.role == "assistant" {
                                            mehh_ai::add_finite_cost(
                                                &mut recorded_usd,
                                                row.message.usage.cost.total,
                                            );
                                        }
                                    }
                                }
                                if kind == "session_info" {
                                    let clean_name =
                                        super::clean_session_name(fast.name.as_deref());
                                    session_infos.insert(id_owned, clean_name);
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut session_name: Option<String> = None;
        if !session_infos.is_empty() {
            let mut cur = persisted_leaf_id
                .filter(|id| parent_map.contains_key(id))
                .or(last_entry_id);
            let mut steps = 0usize;
            while let Some(id) = cur {
                if let Some(opt_name) = session_infos.get(&id) {
                    session_name = opt_name.clone();
                    break;
                }
                steps += 1;
                if steps > entry_count {
                    break;
                }
                cur = parent_map.get(&id).and_then(|p| p.clone());
            }
        }

        if let Some(h) = header {
            summaries.push(SessionSummary {
                assistant_cost_micros: (recorded_usd.is_finite() && recorded_usd > 0.0)
                    .then_some(recorded_usd * 1_000_000.0)
                    .filter(|micros| micros.is_finite() && micros.round() < u64::MAX as f64)
                    .map(|micros| micros.round() as u64),
                path,
                id: h.id,
                timestamp: h.timestamp,
                cwd: h.cwd,
                entry_count,
                name: session_name,
                first_prompt,
            });
        }
    }

    summaries.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    Ok(summaries)
}

fn skip_json_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
}

fn parse_unescaped_json_str<'a>(
    prefix: &'a str,
    bytes: &[u8],
    pos: &mut usize,
) -> Option<&'a str> {
    if bytes.get(*pos) != Some(&b'"') {
        return None;
    }
    *pos += 1;
    let start = *pos;
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if b == b'"' {
            let val = prefix.get(start..*pos)?;
            *pos += 1;
            return Some(val);
        }
        if b == b'\\' || b < 0x20 {
            return None;
        }
        *pos += 1;
    }
    None
}

fn skip_json_value_in_prefix(bytes: &[u8], pos: &mut usize) -> bool {
    let Some(&first) = bytes.get(*pos) else {
        return false;
    };
    match first {
        b'"' => {
            *pos += 1;
            while *pos < bytes.len() {
                let b = bytes[*pos];
                if b == b'\\' {
                    *pos += 2;
                    if *pos > bytes.len() {
                        return false;
                    }
                } else if b == b'"' {
                    *pos += 1;
                    return true;
                } else if b < 0x20 {
                    return false;
                } else {
                    *pos += 1;
                }
            }
            false
        }
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut in_str = false;
            while *pos < bytes.len() {
                let b = bytes[*pos];
                if in_str {
                    if b == b'\\' {
                        *pos += 2;
                        if *pos > bytes.len() {
                            return false;
                        }
                        continue;
                    }
                    if b == b'"' {
                        in_str = false;
                    } else if b < 0x20 {
                        return false;
                    }
                } else {
                    match b {
                        b'"' => in_str = true,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                *pos += 1;
                                return true;
                            }
                        }
                        _ => {}
                    }
                }
                *pos += 1;
            }
            false
        }
        b't' => {
            if bytes[*pos..].starts_with(b"true") {
                *pos += 4;
                true
            } else {
                false
            }
        }
        b'f' => {
            if bytes[*pos..].starts_with(b"false") {
                *pos += 5;
                true
            } else {
                false
            }
        }
        b'n' => {
            if bytes[*pos..].starts_with(b"null") {
                *pos += 4;
                true
            } else {
                false
            }
        }
        b'-' | b'0'..=b'9' => {
            *pos += 1;
            while *pos < bytes.len() {
                let b = bytes[*pos];
                if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                    *pos += 1;
                } else {
                    break;
                }
            }
            true
        }
        _ => false,
    }
}

/// Validate the entire line, including tokens after the bounded prefix.
/// IgnoredAny avoids materializing large tool payloads in the session list.
fn is_well_formed_json_object_line(line: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(line).is_ok()
}

fn line_may_have_cost_key(trimmed: &str) -> bool {
    trimmed.contains("\"cost\"")
        || trimmed.contains("\\u0063")
        || trimmed.contains("\\u006f")
        || trimmed.contains("\\u006F")
        || trimmed.contains("\\u0073")
        || trimmed.contains("\\u0074")
}

/// Extracts `(id, parentId)` from the bounded leading JSON prefix of large (>4 KiB)
/// session lines when `"id"`, `"parentId"`, and `"type"` appear unescaped before byte 512,
/// `"type" != "session_info"`, and `"type" == "message"` lines do not contain `"cost"`.
/// Assumes app-written JSONL lines do not repeat top-level `"id"`, `"parentId"`, or `"type"`
/// keys after byte 512 (duplicate keys follow first-key semantics here, whereas `FastSessionLine`
/// rejects duplicate struct keys via `serde_derive`).
/// Returns `None` to fall back to `FastSessionLine`.
pub(super) fn parse_fast_session_prefix(trimmed: &str) -> Option<(&str, Option<&str>)> {
    if trimmed.len() <= 4096 || !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let end = mehh_ai::floor_char_boundary(trimmed, 512);
    let prefix = &trimmed[..end];
    let bytes = prefix.as_bytes();
    let mut pos = 1usize;
    skip_json_ws(bytes, &mut pos);
    if bytes.get(pos) == Some(&b'}') {
        return None;
    }

    let mut id: Option<&str> = None;
    let mut parent_id_seen = false;
    let mut parent_id: Option<&str> = None;
    let mut kind: Option<&str> = None;

    loop {
        let key = parse_unescaped_json_str(prefix, bytes, &mut pos)?;
        skip_json_ws(bytes, &mut pos);
        if bytes.get(pos) != Some(&b':') {
            return None;
        }
        pos += 1;
        skip_json_ws(bytes, &mut pos);

        match key {
            "id" => {
                if id.is_some() {
                    return None;
                }
                let val = parse_unescaped_json_str(prefix, bytes, &mut pos)?;
                if val.is_empty() {
                    return None;
                }
                id = Some(val);
            }
            "parentId" => {
                if parent_id_seen {
                    return None;
                }
                parent_id_seen = true;
                if bytes.get(pos) == Some(&b'n') && bytes[pos..].starts_with(b"null") {
                    pos += 4;
                    parent_id = None;
                } else {
                    parent_id = Some(parse_unescaped_json_str(prefix, bytes, &mut pos)?);
                }
            }
            "type" => {
                if kind.is_some() {
                    return None;
                }
                let val = parse_unescaped_json_str(prefix, bytes, &mut pos)?;
                if val == "session_info" || (val == "message" && line_may_have_cost_key(trimmed)) {
                    return None;
                }
                kind = Some(val);
            }
            _ => {
                if !skip_json_value_in_prefix(bytes, &mut pos) {
                    return None;
                }
            }
        }

        skip_json_ws(bytes, &mut pos);
        match bytes.get(pos) {
            Some(&b',') => {
                pos += 1;
                if let (Some(id_val), true, Some(_)) = (id, parent_id_seen, kind) {
                    return is_well_formed_json_object_line(trimmed).then_some((id_val, parent_id));
                }
                skip_json_ws(bytes, &mut pos);
            }
            Some(&b'}') => {
                if let (Some(id_val), true, Some(_)) = (id, parent_id_seen, kind) {
                    return is_well_formed_json_object_line(trimmed).then_some((id_val, parent_id));
                }
                return None;
            }
            _ => return None,
        }
    }
}

/// Returns the path of the most recent session file (by header timestamp) for `cwd`
/// by reading only the header line of each `.jsonl` file.
pub fn latest_session_path(cwd: &Path) -> Result<Option<PathBuf>> {
    let dir = session_dir_for_cwd(cwd)?;
    latest_session_path_in_dir(&dir)
}

/// Returns the path of the most recent session file (by header timestamp) inside `dir`
/// by reading only the header line of each `.jsonl` file.
pub fn latest_session_path_in_dir(dir: &Path) -> Result<Option<PathBuf>> {
    let safe_entries = match scan_safe_session_jsonl_files(dir, None) {
        Ok(entries) => entries,
        Err(SafeSessionDirError::SymlinkedDir | SafeSessionDirError::Cancelled) => {
            return Ok(None);
        }
        Err(SafeSessionDirError::ReadDir(err)) => {
            return Err(err).with_context(|| {
                format!("Failed to read session directory: {}", dir.display())
            });
        }
    };

    let mut latest: Option<(String, PathBuf)> = None;
    let mut line = String::new();
    for SafeSessionDirEntry { path, canon_path, .. } in safe_entries {
        let Ok(file) = File::open(&canon_path) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut line_idx = 0usize;
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let current_idx = line_idx;
            line_idx += 1;
            let clean = strip_bom_first_line(&line, current_idx);
            let trimmed = clean.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(h) = serde_json::from_str::<SessionHeader>(trimmed) {
                let replace = latest
                    .as_ref()
                    .is_none_or(|(best_ts, _)| h.timestamp > *best_ts);
                if replace {
                    latest = Some((h.timestamp, path));
                }
            }
            break;
        }
    }

    Ok(latest.map(|(_, path)| path))
}

/// Exports a session file to an optional destination file or to stdout.
/// Returns `Ok(Some(resolved_out))` when written to a file, or `Ok(None)` when written to stdout.
pub fn export_session_to_target(
    input_file: &Path,
    output_file: Option<&Path>,
    cwd: &Path,
) -> Result<Option<PathBuf>> {
    let sm = SessionManager::open_existing_file(input_file, cwd)?;
    if let Some(out) = output_file {
        if out != Path::new("-") {
            let resolved_out = if out.is_absolute() {
                out.to_path_buf()
            } else {
                cwd.join(out)
            };
            sm.export_jsonl(&resolved_out)?;
            return Ok(Some(resolved_out));
        }
    }

    // Both stdout paths share the same serialization, including the final
    // branch selection, so reopening the output restores the active leaf.
    let content = sm.export_bytes()?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&content)?;
    std::io::Write::flush(&mut stdout)?;
    Ok(None)
}

/// Returns true when an existing file's final byte is not a newline, meaning a
/// plain append would be concatenated onto a partial/truncated line.
fn file_needs_leading_newline(path: &Path) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("Failed to inspect session file: {}", path.display()));
        }
    };
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] != b'\n')
}

impl SessionManager {
    fn load_existing_file(file_path: PathBuf) -> Result<Self> {
        let file = File::open(&file_path)
            .with_context(|| format!("Failed to open session file: {}", file_path.display()))?;
        if file.metadata()?.is_dir() {
            anyhow::bail!("Session path is a directory: {}", file_path.display());
        }
        let mut reader = BufReader::new(file);

        let mut header: Option<SessionHeader> = None;
        let mut entries = Vec::new();
        let mut by_id = HashMap::new();
        let mut persisted_leaf_id: Option<String> = None;
        let mut skipped_entries = 0usize;
        let mut line = String::new();
        let mut line_idx = 0usize;

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    line_idx += 1;
                    skipped_entries += 1;
                    continue;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("Failed to read session file: {}", file_path.display())
                    });
                }
            }
            let current_idx = line_idx;
            line_idx += 1;
            let clean = strip_bom_first_line(&line, current_idx);
            let trimmed = clean.trim();
            if trimmed.is_empty() {
                continue;
            }

            if header.is_none() {
                let h: SessionHeader = serde_json::from_str(trimmed).with_context(|| {
                    format!("Failed to parse session header: {}", file_path.display())
                })?;
                header = Some(h);
            } else if let Some(sel_leaf) = PersistedBranchSelection::parse(trimmed) {
                persisted_leaf_id = Some(sel_leaf);
            } else {
                match serde_json::from_str::<SessionEntry>(trimmed) {
                    Ok(entry) => {
                        if entry.id.is_empty() || by_id.contains_key(&entry.id) {
                            skipped_entries += 1;
                            continue;
                        }
                        persisted_leaf_id = None;
                        by_id.insert(entry.id.clone(), entries.len());
                        entries.push(entry);
                    }
                    Err(_) => {
                        skipped_entries += 1;
                    }
                }
            }
        }

        let header = header.ok_or_else(|| {
            anyhow!(
                "Session file is empty or missing header: {}",
                file_path.display()
            )
        })?;
        let leaf_id = persisted_leaf_id
            .filter(|id| by_id.contains_key(id))
            .or_else(|| entries.last().map(|e| e.id.clone()));

        let needs_leading_newline = file_needs_leading_newline(&file_path)?;
        Ok(Self {
            header,
            entries,
            by_id,
            leaf_id,
            file_path: Some(file_path),
            header_persisted: true,
            needs_leading_newline,
            skipped_entries,
        })
    }

    /// Opens an existing session file on disk (resolving relative paths against `cwd`);
    /// fails if the path does not exist.
    pub fn open_existing_file(path: &Path, cwd: &Path) -> Result<Self> {
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        Self::load_existing_file(resolved)
    }

    /// Opens an existing session file on disk after validating session-store and security boundaries.
    ///
    /// Direct non-symlink `.jsonl` files inside `session_dir_for_cwd(cwd)` or `active_session_dir`
    /// (excluding `~/.mehh/agent/*`) are permitted without requiring workspace-only containment.
    /// All other paths must additionally pass `path_policy.validate`. Protected path
    /// components are rejected on every path, exempting only the `.mehh` component of
    /// the default sessions root itself.
    pub fn open_session_checked(
        raw_path: &Path,
        cwd: &Path,
        active_session_dir: Option<&Path>,
        path_policy: &mehh_tools::core::context::PathPolicy,
    ) -> Result<Self> {
        let resolved = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            cwd.join(raw_path)
        };

        let norm_target = mehh_tools::core::context::normalize_path_for_comparison(
            &mehh_tools::core::context::canonicalize_lossy(&resolved),
        );
        let agent_dir_norm = crate::user_home_dir().map(|h| {
            mehh_tools::core::context::normalize_path_for_comparison(
                &mehh_tools::core::context::canonicalize_lossy(&h.join(".mehh").join("agent")),
            )
        });
        let in_agent_dir = agent_dir_norm
            .as_ref()
            .is_some_and(|ad| norm_target == *ad || norm_target.starts_with(ad));
        if in_agent_dir {
            anyhow::bail!("Session path points to a protected directory or credential file");
        }

        let is_direct_non_symlink_jsonl = std::fs::symlink_metadata(&resolved)
            .ok()
            .is_some_and(|meta| !crate::skills::is_link_metadata(&meta) && meta.file_type().is_file())
            && resolved
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));

        let (in_allowed_session_dir, in_default_session_dir) = if is_direct_non_symlink_jsonl {
            let parent_norm = resolved
                .parent()
                .filter(|p| !crate::skills::is_link_entry(p))
                .map(|p| {
                    mehh_tools::core::context::normalize_path_for_comparison(
                        &mehh_tools::core::context::canonicalize_lossy(p),
                    )
                });
            let default_dir_norm = session_dir_for_cwd(cwd)
                .ok()
                .filter(|d| !crate::skills::is_link_entry(d))
                .map(|d| {
                    mehh_tools::core::context::normalize_path_for_comparison(
                        &mehh_tools::core::context::canonicalize_lossy(&d),
                    )
                });
            let active_dir_norm = active_session_dir
                .filter(|d| !crate::skills::is_link_entry(d))
                .map(|d| {
                    mehh_tools::core::context::normalize_path_for_comparison(
                        &mehh_tools::core::context::canonicalize_lossy(d),
                    )
                });
            let in_default = matches!((&default_dir_norm, &parent_norm), (Some(d), Some(p)) if d == p);
            let in_active = matches!((&active_dir_norm, &parent_norm), (Some(a), Some(p)) if a == p);
            (in_default || in_active, in_default)
        } else {
            (false, false)
        };

        if !in_allowed_session_dir {
            path_policy.validate(&resolved).map_err(|e| anyhow!("{e}"))?;
        }
        // Protected components are rejected on every path. The one exemption
        // is the `.mehh` component of the default sessions root itself
        // (`~/.mehh/sessions/<hash>/`), which every legitimate default
        // session path contains; a protected component anywhere else —
        // including an active_session_dir pointing at e.g. ~/.ssh — fails closed.
        let norm_target_str = norm_target.to_string_lossy();
        let has_protected_component = norm_target_str
            .split(['/', '\\'])
            .filter(|comp| !comp.is_empty())
            .any(|comp| {
                crate::tool_inspection::is_protected_path_component(comp)
                    && !(in_default_session_dir && comp.eq_ignore_ascii_case(".mehh"))
            });
        if has_protected_component {
            anyhow::bail!("Session path points to a protected directory or credential file");
        }

        Self::load_existing_file(resolved)
    }

    fn init_file_with_id(file_path: PathBuf, cwd_buf: &Path, id: String) -> Result<Self> {
        let header = SessionHeader {
            kind: "session".to_string(),
            version: 3,
            id,
            timestamp: now_iso8601(),
            cwd: cwd_buf.to_string_lossy().to_string(),
            parent_session: None,
        };

        let header_line = format!("{}\n", serde_json::to_string(&header)?);
        crate::settings::write_file_atomic(&file_path, header_line.as_bytes(), true)?;

        Ok(Self {
            header,
            entries: Vec::new(),
            by_id: HashMap::new(),
            leaf_id: None,
            file_path: Some(file_path),
            header_persisted: true,
            needs_leading_newline: false,
            skipped_entries: 0,
        })
    }

    /// Async counterpart to [`Self::open_session_checked`] that offloads file validation and loading
    /// to a blocking task.
    pub async fn open_session_checked_async(
        raw_path: &Path,
        cwd: &Path,
        active_session_dir: Option<&Path>,
        path_policy: &mehh_tools::core::context::PathPolicy,
    ) -> Result<Self> {
        let raw_path = raw_path.to_path_buf();
        let cwd = cwd.to_path_buf();
        let active_session_dir = active_session_dir.map(Path::to_path_buf);
        let path_policy = path_policy.clone();
        tokio::task::spawn_blocking(move || {
            Self::open_session_checked(
                &raw_path,
                &cwd,
                active_session_dir.as_deref(),
                &path_policy,
            )
        })
        .await
        .map_err(|e| anyhow::anyhow!("Open session task failed: {e}"))?
    }

    fn init_lazy_with_id(file_path: PathBuf, cwd_buf: &Path, id: String) -> Self {
        let header = SessionHeader {
            kind: "session".to_string(),
            version: 3,
            id,
            timestamp: now_iso8601(),
            cwd: cwd_buf.to_string_lossy().to_string(),
            parent_session: None,
        };

        Self {
            header,
            entries: Vec::new(),
            by_id: HashMap::new(),
            leaf_id: None,
            file_path: Some(file_path),
            header_persisted: false,
            needs_leading_newline: false,
            skipped_entries: 0,
        }
    }

    /// Serialize lookup and creation so concurrent CLI invocations cannot allocate the ID twice.
    pub fn open_or_create_by_id(dir: &Path, cwd: &Path, id: &str) -> Result<Self> {
        anyhow::ensure!(!dir.try_exists()? || !crate::skills::is_link_entry(dir), "Cannot select a session ID in a linked directory");
        with_session_file_lock(&dir.join(".session-ids"), || {
            if let Some(path) = find_exact_session_path_in_dir(dir, id)? {
                return Self::load_existing_file(path);
            }
            let (path, _) = Self::fresh_session_path(dir);
            Self::create_file_with_id(path, cwd, id)
        })
    }

    /// Creates a new session file on disk with an explicit session ID in its header.
    pub fn create_file_with_id(
        path: impl Into<PathBuf>,
        cwd: impl Into<PathBuf>,
        id: impl Into<String>,
    ) -> Result<Self> {
        Self::init_file_with_id(path.into(), &cwd.into(), id.into())
    }

    /// Creates a new unique session file under `dir` using a timestamp + UUIDv7 filename.
    /// Disk creation is deferred until the first entry, session name, or branch is persisted.
    pub fn create_file_in_dir(
        dir: impl Into<PathBuf>,
        cwd: impl Into<PathBuf>,
    ) -> Result<Self> {
        let (path, id) = Self::fresh_session_path(&dir.into());
        Ok(Self::init_lazy_with_id(path, &cwd.into(), id))
    }

    fn fresh_session_path(dir: &Path) -> (PathBuf, String) {
        let ts = now_iso8601().replace(':', "-");
        let id = Uuid::now_v7().to_string();
        (dir.join(format!("{ts}_{id}.jsonl")), id)
    }

    /// Opens or initializes a session file on disk.
    pub fn open_file(path: impl Into<PathBuf>, cwd: impl Into<PathBuf>) -> Result<Self> {
        let file_path = path.into();
        let cwd_buf = cwd.into();

        match Self::load_existing_file(file_path.clone()) {
            Ok(session) => Ok(session),
            Err(err) => {
                let is_not_found = err
                    .chain()
                    .any(|cause| {
                        cause
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
                    });
                if !is_not_found {
                    return Err(err);
                }

                Self::init_file_with_id(file_path, &cwd_buf, Uuid::now_v7().to_string())
            }
        }
    }

    /// Appends a generic entry to the session tree under the current `leaf_id`.
    pub fn append_entry(&mut self, kind: SessionEntryKind) -> Result<String> {
        let mut ids = self.append_entries(std::iter::once(kind))?;
        ids.pop()
            .ok_or_else(|| anyhow!("append_entries unexpectedly returned zero IDs"))
    }

    pub fn prepare_append_entries<I>(&self, kinds: I) -> Result<PreparedSessionAppend>
    where
        I: IntoIterator<Item = SessionEntryKind>,
    {
        let mut prepared: Vec<SessionEntry> = Vec::new();
        let mut batch_ids: HashSet<String> = HashSet::new();
        let mut parent_id = self.leaf_id.clone();

        for kind in kinds {
            let id = Uuid::now_v7().to_string();
            if self.by_id.contains_key(&id) || !batch_ids.insert(id.clone()) {
                anyhow::bail!("Duplicate session entry ID: {id}");
            }
            let entry = SessionEntry {
                id: id.clone(),
                parent_id,
                timestamp: now_iso8601(),
                kind,
            };
            parent_id = Some(id);
            prepared.push(entry);
        }

        let disk_plan = if prepared.is_empty() {
            None
        } else {
            self.file_path.as_ref().map(|path| SessionDiskWritePlan {
                path: path.clone(),
                header: self.header.clone(),
                header_persisted: self.header_persisted,
                needs_leading_newline: self.needs_leading_newline,
            })
        };

        Ok(PreparedSessionAppend {
            entries: prepared,
            disk_plan,
        })
    }

    fn with_append_writer_locked<F>(path: &Path, err_context: String, write: F) -> Result<()>
    where
        F: FnOnce(&mut std::io::BufWriter<File>) -> Result<()>,
    {
        with_session_file_lock(path, || {
            let mut opts = OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600)
                    .custom_flags(mehh_sandbox::o_nofollow_flag() | mehh_sandbox::o_nonblock_flag());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES,
                    FILE_WRITE_DATA, WRITE_DAC,
                };
                // Preserve append-only semantics and request FILE_READ_ATTRIBUTES for GetFileInformationByHandle.
                opts.access_mode(
                    (FILE_GENERIC_WRITE & !FILE_WRITE_DATA) | FILE_READ_ATTRIBUTES | WRITE_DAC,
                )
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            let file = opts.open(path).with_context(|| err_context.clone())?;
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                mehh_sandbox::verify_file_owner_and_single_link(&file)
                    .map_err(|e| anyhow::anyhow!("Refusing non-private session file: {e}"))?;
                crate::settings::restrict_to_current_user_windows_handle(file.as_raw_handle())?;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let meta = file.metadata()?;
                if !meta.is_file() || meta.uid() != mehh_sandbox::current_euid() || meta.nlink() != 1 {
                    anyhow::bail!("Refusing non-private session file");
                }
                if meta.mode() & 0o7777 != 0o600 {
                    mehh_sandbox::restrict_file_to_current_user(&file)?;
                }
            }
            let mut writer = std::io::BufWriter::new(file);
            write(&mut writer)?;
            writer.flush()?;
            // A flush only reaches the OS page cache; a crash could still lose
            // the last entry. Force it to stable storage before updating memory.
            writer.get_ref().sync_all()?;
            Ok(())
        })
    }

    fn write_prepared_append_blocking(prepared: &PreparedSessionAppend) -> Result<bool> {
        let Some(plan) = &prepared.disk_plan else {
            return Ok(false);
        };
        if !plan.header_persisted {
            return with_session_file_lock(&plan.path, || {
                let mut buf = Vec::with_capacity(
                    prepared.entries.len().saturating_mul(256).saturating_add(256),
                );
                serde_json::to_writer(&mut buf, &plan.header)?;
                buf.push(b'\n');
                for entry in &prepared.entries {
                    serde_json::to_writer(&mut buf, entry)?;
                    buf.push(b'\n');
                }
                crate::settings::write_file_atomic(&plan.path, &buf, true)?;
                Ok(true)
            });
        }

        Self::with_append_writer_locked(
            &plan.path,
            format!("Failed to append to session file: {}", plan.path.display()),
            |writer| {
                if plan.needs_leading_newline {
                    writer.write_all(b"\n")?;
                }
                for entry in &prepared.entries {
                    serde_json::to_writer(&mut *writer, entry)?;
                    writer.write_all(b"\n")?;
                }
                Ok(())
            },
        )?;
        Ok(true)
    }

    fn mark_needs_leading_newline(&mut self) {
        self.needs_leading_newline = true;
    }

    fn commit_prepared_append(
        &mut self,
        prepared: PreparedSessionAppend,
        wrote_to_disk: bool,
    ) -> Vec<String> {
        if wrote_to_disk {
            self.header_persisted = true;
            self.needs_leading_newline = false;
        }
        let mut ids = Vec::with_capacity(prepared.entries.len());
        for entry in prepared.entries {
            let idx = self.entries.len();
            ids.push(entry.id.clone());
            self.by_id.insert(entry.id.clone(), idx);
            self.leaf_id = Some(entry.id.clone());
            self.entries.push(entry);
        }
        ids
    }

    pub async fn execute_prepared_append_async(
        &mut self,
        prepared: PreparedSessionAppend,
    ) -> Result<Vec<String>> {
        if prepared.entries.is_empty() {
            return Ok(Vec::new());
        }
        let wrote_to_disk = if prepared.has_disk_plan() {
            if prepared.is_append_disk_plan() {
                self.mark_needs_leading_newline();
            }
            let (res, prepared_back) = tokio::task::spawn_blocking(move || {
                let res = Self::write_prepared_append_blocking(&prepared);
                (res, prepared)
            })
            .await
            .map_err(|e| anyhow!("Session persistence task panicked: {e}"))?;
            let wrote = res?;
            return Ok(self.commit_prepared_append(prepared_back, wrote));
        } else {
            false
        };
        Ok(self.commit_prepared_append(prepared, wrote_to_disk))
    }

    /// Appends multiple entries to the session tree in a single buffered write and `sync_all`.
    pub fn append_entries<I>(&mut self, kinds: I) -> Result<Vec<String>>
    where
        I: IntoIterator<Item = SessionEntryKind>,
    {
        let prepared = self.prepare_append_entries(kinds)?;
        if prepared.entries.is_empty() {
            return Ok(Vec::new());
        }
        if prepared.is_append_disk_plan() {
            self.mark_needs_leading_newline();
        }
        let wrote_to_disk = Self::write_prepared_append_blocking(&prepared)?;
        Ok(self.commit_prepared_append(prepared, wrote_to_disk))
    }

    fn serialize_branch_selection_line(entry_id: &str, prepend_nl: bool) -> Result<Vec<u8>> {
        let mut line = Vec::with_capacity(128);
        if prepend_nl {
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, &PersistedBranchSelection::new(entry_id))?;
        line.push(b'\n');
        Ok(line)
    }

    fn write_initial_branch_file_blocking(
        path: &Path,
        header: &SessionHeader,
        entries: &[SessionEntry],
        entry_id: &str,
    ) -> Result<()> {
        with_session_file_lock(path, || {
            let mut buf = Vec::with_capacity(entries.len().saturating_mul(256).saturating_add(512));
            serde_json::to_writer(&mut buf, header)?;
            buf.push(b'\n');
            for entry in entries {
                serde_json::to_writer(&mut buf, entry)?;
                buf.push(b'\n');
            }
            serde_json::to_writer(&mut buf, &PersistedBranchSelection::new(entry_id))?;
            buf.push(b'\n');
            crate::settings::write_file_atomic(path, &buf, true)?;
            Ok(())
        })
    }

    fn append_branch_selection_blocking(path: &Path, selection_line: &[u8]) -> Result<()> {
        Self::with_append_writer_locked(
            path,
            format!(
                "Failed to persist branch selection to session file: {}",
                path.display()
            ),
            |writer| {
                writer.write_all(selection_line)?;
                Ok(())
            },
        )
    }

    /// Branches conversation from the specified entry ID and persists active branch selection.
    pub fn branch_from(&mut self, entry_id: &str) -> Result<()> {
        if !self.by_id.contains_key(entry_id) {
            return Err(anyhow!("Entry ID not found in session: {entry_id}"));
        }
        if let Some(path) = self.file_path.clone() {
            if !self.header_persisted {
                Self::write_initial_branch_file_blocking(
                    &path,
                    &self.header,
                    &self.entries,
                    entry_id,
                )?;
            } else {
                let selection_line =
                    Self::serialize_branch_selection_line(entry_id, self.needs_leading_newline)?;
                // Preserve partial-write recovery if the append fails before completion.
                self.needs_leading_newline = true;
                Self::append_branch_selection_blocking(&path, &selection_line)?;
            }
            self.header_persisted = true;
            self.needs_leading_newline = false;
        }
        // Only after the selection is durable may memory follow the disk.
        self.leaf_id = Some(entry_id.to_string());
        Ok(())
    }

    /// Async counterpart to [`Self::branch_from`] that offloads blocking disk persistence
    /// (`write_file_atomic` or `append` + `sync_all`) to `tokio::task::spawn_blocking`.
    pub(crate) async fn branch_from_async(&mut self, entry_id: &str) -> Result<()> {
        if !self.by_id.contains_key(entry_id) {
            return Err(anyhow!("Entry ID not found in session: {entry_id}"));
        }
        if let Some(path) = self.file_path.clone() {
            if !self.header_persisted {
                let header = self.header.clone();
                let entries = self.entries.clone();
                let target_id = entry_id.to_string();
                tokio::task::spawn_blocking(move || {
                    Self::write_initial_branch_file_blocking(&path, &header, &entries, &target_id)
                })
                .await
                .map_err(|e| anyhow!("Session branch persistence task panicked: {e}"))??;
            } else {
                let selection_line =
                    Self::serialize_branch_selection_line(entry_id, self.needs_leading_newline)?;
                // Preserve partial-write recovery if the append fails before completion.
                self.needs_leading_newline = true;
                tokio::task::spawn_blocking(move || {
                    Self::append_branch_selection_blocking(&path, &selection_line)
                })
                .await
                .map_err(|e| anyhow!("Session branch persistence task panicked: {e}"))??;
            }
            self.header_persisted = true;
            self.needs_leading_newline = false;
        }
        // Only after the selection is durable may memory follow the disk.
        self.leaf_id = Some(entry_id.to_string());
        Ok(())
    }

    /// Serializes the header, every entry, and the active leaf as JSONL bytes.
    /// The trailing branch-selection line is required when the leaf is not the
    /// last stored entry; `open_file` otherwise restores that newer entry.
    fn export_bytes(&self) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(self.entries.len().saturating_mul(256).saturating_add(256));
        serde_json::to_writer(&mut buf, &self.header)?;
        buf.push(b'\n');
        for entry in &self.entries {
            serde_json::to_writer(&mut buf, entry)?;
            buf.push(b'\n');
        }
        if let Some(leaf_id) = &self.leaf_id {
            if self.entries.last().map(|e| e.id.as_str()) != Some(leaf_id.as_str()) {
                serde_json::to_writer(&mut buf, &PersistedBranchSelection::new(leaf_id))?;
                buf.push(b'\n');
            }
        }
        Ok(buf)
    }

    /// Exports the entire session as a JSONL file to `output_path`.
    pub fn export_jsonl(&self, output_path: &Path) -> Result<()> {
        let content = self.export_bytes()?;
        crate::settings::write_file_atomic(output_path, &content, true)
    }

    /// Async counterpart to [`Self::export_jsonl`] that offloads file writes to a blocking task.
    pub async fn export_jsonl_async(&self, output_path: &Path) -> Result<()> {
        let content = self.export_bytes()?;
        let output_path = output_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            crate::settings::write_file_atomic(&output_path, &content, true)
        })
        .await
        .map_err(|e| anyhow::anyhow!("Session export task failed: {e}"))?
    }

    /// Creates a default file-backed session manager for the given working directory.
    /// Disk creation is deferred until the first entry, session name, or branch is persisted.
    pub fn create_default_file(cwd: impl Into<PathBuf>) -> Result<Self> {
        let cwd_buf = cwd.into();
        let dir = session_dir_for_cwd(&cwd_buf)?;
        let (path, id) = Self::fresh_session_path(&dir);
        Ok(Self::init_lazy_with_id(path, &cwd_buf, id))
    }

    /// Resets the session to a fresh session, assigning a new file path in the same directory
    /// if file-backed. Disk creation is deferred until the first entry, name, or branch is persisted.
    pub fn new_session(&mut self) -> Result<()> {
        self.reset_as_new_session(None);
        Ok(())
    }

    /// Starts a fresh child session linked to the current session via `SessionHeader.parent_session`.
    pub fn new_child_session(&mut self) -> Result<()> {
        let parent_session = if self.header_persisted {
            self.file_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .or_else(|| Some(self.session_id().to_string()))
        } else {
            Some(self.session_id().to_string())
        };
        self.reset_as_new_session(parent_session);
        Ok(())
    }

    fn reset_as_new_session(&mut self, parent_session: Option<String>) {
        let id = Uuid::now_v7().to_string();
        let timestamp = now_iso8601();
        let mut new_header = self.header.clone();
        new_header.id = id.clone();
        new_header.timestamp = timestamp.clone();
        new_header.parent_session = parent_session;

        self.file_path = self.derive_child_session_path(&id, &timestamp);
        self.header_persisted = false;

        self.header = new_header;
        self.entries.clear();
        self.by_id.clear();
        self.leaf_id = None;
        self.needs_leading_newline = false;
        self.skipped_entries = 0;
    }

    fn derive_child_session_path(&self, session_id: &str, timestamp: &str) -> Option<PathBuf> {
        let existing_path = self.file_path.as_ref()?;
        let parent = existing_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let ts = timestamp.replace(':', "-");
        Some(parent.join(format!("{ts}_{session_id}.jsonl")))
    }

    fn prepare_derived_session(
        &self,
        target_entry_id: Option<&str>,
        parent_session: Option<String>,
    ) -> Result<PreparedChildSession> {
        if let Some(target_id) = target_entry_id {
            if !self.by_id.contains_key(target_id) {
                anyhow::bail!("Target entry ID not found in session: {target_id}");
            }
        }

        let target = target_entry_id.or(self.leaf_id.as_deref());
        let path_indices = self.collect_path_indices(target);

        let new_id = Uuid::now_v7().to_string();
        let timestamp = now_iso8601();
        let new_session_path = self.derive_child_session_path(&new_id, &timestamp);
        // Persist only when the derived session has a path to write and
        // content worth writing (or the source file already exists), so a
        // clone/fork of an unreachable leaf stays lazy instead of leaving a
        // header-only file behind.
        let should_persist =
            new_session_path.is_some() && (self.header_persisted || !path_indices.is_empty());
        let new_header = SessionHeader {
            kind: "session".to_string(),
            version: 3,
            id: new_id,
            timestamp,
            cwd: self.header.cwd.clone(),
            parent_session,
        };

        let mut content = Vec::with_capacity(if should_persist {
            path_indices.len().saturating_mul(256).saturating_add(256)
        } else {
            0
        });
        if should_persist {
            serde_json::to_writer(&mut content, &new_header)?;
            content.push(b'\n');
        }

        let mut entries = Vec::with_capacity(path_indices.len());
        let mut by_id = HashMap::with_capacity(path_indices.len());

        for &idx in &path_indices {
            let entry = self.entries[idx].clone();
            if should_persist {
                serde_json::to_writer(&mut content, &entry)?;
                content.push(b'\n');
            }
            by_id.insert(entry.id.clone(), entries.len());
            entries.push(entry);
        }

        let pending_write = if should_persist {
            new_session_path.clone().map(|dest| (dest, content))
        } else {
            None
        };

        let leaf_id = target.map(str::to_string);
        let manager = SessionManager {
            header: new_header,
            entries,
            by_id,
            leaf_id,
            file_path: new_session_path,
            header_persisted: should_persist,
            needs_leading_newline: false,
            skipped_entries: 0,
        };
        Ok((manager, pending_write))
    }

    fn write_pending_child_sync(
        pending_write: Option<(PathBuf, Vec<u8>)>,
        kind: &str,
    ) -> Result<()> {
        if let Some((dest_path, content)) = pending_write {
            crate::settings::write_file_atomic(&dest_path, &content, true).with_context(|| {
                format!("Failed to create {kind} session file: {}", dest_path.display())
            })?;
        }
        Ok(())
    }

    async fn write_pending_child_async(
        pending_write: Option<(PathBuf, Vec<u8>)>,
        kind: &str,
        task_kind: &str,
    ) -> Result<()> {
        if let Some((dest_path, content)) = pending_write {
            let kind = kind.to_string();
            tokio::task::spawn_blocking(move || {
                crate::settings::write_file_atomic(&dest_path, &content, true).with_context(|| {
                    format!("Failed to create {kind} session file: {}", dest_path.display())
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("Session {task_kind} task failed: {e}"))??;
        }
        Ok(())
    }

    /// Forks session at `target_entry_id` (or current leaf if None), copying the branch path
    /// into a new session in the same directory (or in memory) with `parent_session` set.
    pub fn fork_at(&self, target_entry_id: Option<&str>) -> Result<SessionManager> {
        let parent_session = if self.header_persisted {
            self.file_path.as_ref().map(|p| p.display().to_string())
        } else {
            None
        };
        let (manager, pending_write) =
            self.prepare_derived_session(target_entry_id, parent_session)?;
        Self::write_pending_child_sync(pending_write, "forked")?;
        Ok(manager)
    }

    /// Async counterpart to [`Self::fork_at`] that offloads file creation to a blocking task.
    pub async fn fork_at_async(
        &self,
        target_entry_id: Option<&str>,
    ) -> Result<SessionManager> {
        let parent_session = if self.header_persisted {
            self.file_path.as_ref().map(|p| p.display().to_string())
        } else {
            None
        };
        let (manager, pending_write) =
            self.prepare_derived_session(target_entry_id, parent_session)?;
        Self::write_pending_child_async(pending_write, "forked", "fork").await?;
        Ok(manager)
    }

    /// Duplicates the active path up to current leaf into a brand new session with `parent_session: None`.
    pub fn clone_at_leaf(&self) -> Result<SessionManager> {
        let (manager, pending_write) = self.prepare_derived_session(None, None)?;
        Self::write_pending_child_sync(pending_write, "cloned")?;
        Ok(manager)
    }

    /// Async counterpart to [`Self::clone_at_leaf`] that offloads file creation to a blocking task.
    pub async fn clone_at_leaf_async(&self) -> Result<SessionManager> {
        let (manager, pending_write) = self.prepare_derived_session(None, None)?;
        Self::write_pending_child_async(pending_write, "cloned", "clone").await?;
        Ok(manager)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_prefix_rejects_bad_tokens_after_large_body() {
        for token in ["nul", "1.", "true false", "[1,]"] {
            let line = format!(r#"{{"id":"x","parentId":null,"type":"custom","pad":"{}","bad":{token}}}"#,
                "x".repeat(5000));
            assert!(parse_fast_session_prefix(&line).is_none(), "{token}");
        }
    }

    #[test]
    fn fuzz_session_prefix_must_fall_back_on_invalid_json() {
        let prefix = br#"{"id":"abc","parentId":null,"type":"custom","body":""#;
        for input in mehh_test_support::mutated_inputs(prefix) {
            let line = format!("{}{}\"}}", String::from_utf8_lossy(&input), "x".repeat(4096));
            if let Some((id, parent)) = parse_fast_session_prefix(&line) {
                let json: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(json["id"], id);
                assert_eq!(json["parentId"].as_str(), parent);
            }
        }
    }

    #[test]
    fn property_fast_prefix_matches_json_and_rejects_damaged_records() {
        for id in ["abc", "đường", "漢字"] {
            for parent in [None, Some("root")] {
                for pad in [4096, 4100, 8192] {
                    let line = format!(r#"{{"id":"{id}","parentId":{},"type":"custom","body":"{}"}}"#,
                        serde_json::to_string(&parent).unwrap(), "x".repeat(pad));
                    let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(parse_fast_session_prefix(&line),
                        Some((parsed["id"].as_str().unwrap(), parsed["parentId"].as_str())));
                    for cut in [1, 4, 25] {
                        let broken = format!("{}}}", &line[..line.len() - cut - 1]);
                        assert!(parse_fast_session_prefix(&broken).is_none());
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn append_restricts_existing_session_before_adding_data() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::TempTestDir::new("append_private");
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, b"first\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        SessionManager::with_append_writer_locked(&path, "append".into(), |w| {
            assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
            w.write_all(b"second\n")?;
            Ok(())
        }).unwrap();
        let link = dir.path().join("linked.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(SessionManager::with_append_writer_locked(&link, "append".into(), |_| Ok(())).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"first\nsecond\n");

        // Pre-existing FIFO must fail immediately via O_NONBLOCK instead of hanging on open().
        let fifo = dir.path().join("pipe.jsonl");
        if std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            assert!(SessionManager::with_append_writer_locked(&fifo, "append".into(), |_| Ok(())).is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn append_restricts_existing_session_and_rejects_hardlink_on_windows() {
        let dir = crate::TempTestDir::new("append_private_win");
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, b"first\n").unwrap();
        SessionManager::with_append_writer_locked(&path, "append".into(), |w| {
            w.write_all(b"second\n")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first\nsecond\n");
        let file = std::fs::File::open(&path).unwrap();
        let user_sid = mehh_sandbox::verify_file_owner_and_single_link(&file).unwrap();
        let sddl = mehh_sandbox::file_dacl_sddl(&path).unwrap();
        let has_user = sddl.contains(&user_sid)
            || (user_sid.ends_with("-500") && sddl.contains(";;;LA)"));
        assert!(
            sddl.starts_with("D:P") && has_user,
            "expected protected private DACL for {user_sid}, got {sddl}"
        );

        let hardlink = dir.path().join("hardlink.jsonl");
        std::fs::hard_link(&path, &hardlink).unwrap();
        assert!(
            SessionManager::with_append_writer_locked(&hardlink, "append".into(), |_| Ok(()))
                .is_err()
        );
    }

    #[test]
    fn list_sessions_counts_large_assistant_cost_and_guards_non_finite_cost() {
        let dir = crate::TempTestDir::new("list_large_and_inf_cost");
        let sess_dir = dir.path().join("sessions");
        std::fs::create_dir_all(&sess_dir).unwrap();

        let header = SessionHeader {
            kind: "session".to_string(),
            version: 3,
            id: "sess-cost-large".to_string(),
            timestamp: "2026-12-01T00:00:00.000Z".to_string(),
            cwd: "ws".to_string(),
            parent_session: None,
        };
        let u1 = SessionEntry {
            id: "u1".to_string(),
            parent_id: None,
            timestamp: "2026-12-01T00:00:01.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::User(mehh_ai::UserMessage {
                    content: mehh_ai::UserContent::Text("hello".to_string()),
                    timestamp: 1,
                }),
            },
        };
        let mut big_msg = mehh_ai::faux_assistant_message("x".repeat(5000));
        big_msg.usage.cost.total = 0.0025;
        let a_big = SessionEntry {
            id: "a_big".to_string(),
            parent_id: Some("u1".to_string()),
            timestamp: "2026-12-01T00:00:02.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(big_msg),
            },
        };
        let a_big_line = serde_json::to_string(&a_big).unwrap();
        assert!(a_big_line.len() > 4096);
        assert!(parse_fast_session_prefix(&a_big_line).is_none());

        let mut small_msg = mehh_ai::faux_assistant_message("ok");
        small_msg.usage.cost.total = 0.005;
        let a_small = SessionEntry {
            id: "a_small".to_string(),
            parent_id: Some("a_big".to_string()),
            timestamp: "2026-12-01T00:00:03.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(small_msg),
            },
        };
        std::fs::write(
            sess_dir.join("large_cost.jsonl"),
            [
                serde_json::to_string(&header).unwrap(),
                serde_json::to_string(&u1).unwrap(),
                a_big_line,
                serde_json::to_string(&a_small).unwrap(),
            ]
            .join("\n"),
        )
        .unwrap();

        // Valid JSON with huge finite cost (`1e308`) must stay finite in `add_finite_cost`
        // and yield `None` instead of overflowing `(usd * 1e6).round() as u64` to `u64::MAX`.
        let huge_dir = dir.path().join("sessions_huge");
        std::fs::create_dir_all(&huge_dir).unwrap();
        let mut huge_header = header.clone();
        huge_header.id = "sess-cost-huge".to_string();
        let huge_line = format!(
            r#"{{"id":"a_huge","parentId":"u1","timestamp":"2026-12-01T00:00:04.000Z","type":"message","message":{{"role":"assistant","content":[],"api":"faux","provider":"faux","model":"faux","usage":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":1e308}}}},"stopReason":"stop","timestamp":4,"pad":"{}"}}}}"#,
            "z".repeat(4500)
        );
        assert!(serde_json::from_str::<serde_json::Value>(&huge_line).is_ok());
        assert!(parse_fast_session_prefix(&huge_line).is_none());
        std::fs::write(
            huge_dir.join("huge_cost.jsonl"),
            [
                serde_json::to_string(&huge_header).unwrap(),
                serde_json::to_string(&u1).unwrap(),
                serde_json::to_string(&a_small).unwrap(),
                huge_line,
            ]
            .join("\n"),
        )
        .unwrap();

        // Escaped JSON key `"\u0063ost"` must bypass the fast path and still be summed.
        let escaped_dir = dir.path().join("sessions_escaped");
        std::fs::create_dir_all(&escaped_dir).unwrap();
        let mut escaped_header = header.clone();
        escaped_header.id = "sess-cost-escaped".to_string();
        let escaped_line = format!(
            r#"{{"id":"a_esc","parentId":"u1","timestamp":"2026-12-01T00:00:05.000Z","type":"message","message":{{"role":"assistant","content":[],"api":"faux","provider":"faux","model":"faux","usage":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"\u0063ost":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0.0025}}}},"stopReason":"stop","timestamp":5,"pad":"{}"}}}}"#,
            "e".repeat(4500)
        );
        assert!(parse_fast_session_prefix(&escaped_line).is_none());
        std::fs::write(
            escaped_dir.join("escaped_cost.jsonl"),
            [
                serde_json::to_string(&escaped_header).unwrap(),
                serde_json::to_string(&u1).unwrap(),
                escaped_line,
            ]
            .join("\n"),
        )
        .unwrap();

        // Two finite f64::MAX entries stay finite in add_finite_cost, and overflow in u64 micros returns None.
        let max_dir = dir.path().join("sessions_max");
        std::fs::create_dir_all(&max_dir).unwrap();
        let mut max_header = header.clone();
        max_header.id = "sess-cost-max".to_string();
        let mut m1 = mehh_ai::faux_assistant_message("m1".repeat(2500));
        m1.usage.cost.total = f64::MAX;
        let a_max1 = SessionEntry {
            id: "a_max1".to_string(),
            parent_id: Some("u1".to_string()),
            timestamp: "2026-12-01T00:00:02.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(m1),
            },
        };
        let mut m2 = mehh_ai::faux_assistant_message("m2");
        m2.usage.cost.total = f64::MAX;
        let a_max2 = SessionEntry {
            id: "a_max2".to_string(),
            parent_id: Some("a_max1".to_string()),
            timestamp: "2026-12-01T00:00:03.000Z".to_string(),
            kind: SessionEntryKind::Message {
                message: Message::Assistant(m2),
            },
        };
        std::fs::write(
            max_dir.join("max_cost.jsonl"),
            [
                serde_json::to_string(&max_header).unwrap(),
                serde_json::to_string(&u1).unwrap(),
                serde_json::to_string(&a_max1).unwrap(),
                serde_json::to_string(&a_max2).unwrap(),
            ]
            .join("\n"),
        )
        .unwrap();

        let listed = list_sessions_in_dir(&sess_dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].assistant_cost_micros, Some(7500));

        let listed_huge = list_sessions_in_dir(&huge_dir).unwrap();
        assert_eq!(listed_huge.len(), 1);
        assert_eq!(
            listed_huge[0].assistant_cost_micros, None,
            "1e308 USD overflows u64 micros and must return None rather than u64::MAX"
        );

        let listed_escaped = list_sessions_in_dir(&escaped_dir).unwrap();
        assert_eq!(listed_escaped.len(), 1);
        assert_eq!(listed_escaped[0].assistant_cost_micros, Some(2500));

        let listed_max = list_sessions_in_dir(&max_dir).unwrap();
        assert_eq!(listed_max.len(), 1);
        assert_eq!(
            listed_max[0].assistant_cost_micros, None,
            "f64::MAX USD overflows u64 micros and must return None rather than u64::MAX"
        );
    }
}
