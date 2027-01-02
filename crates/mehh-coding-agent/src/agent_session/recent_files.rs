use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};

use mehh_tools::core::context::{normalize_path_for_comparison, PathPolicy};

const MAX_RECENT_FILES: usize = 5;
const MAX_RECENT_FILES_MANIFEST_BYTES: usize = 4096;
const MAX_INSPECT_READ_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub(crate) struct RecentFileEntry {
    pub(crate) path: PathBuf,
    pub(crate) rel_display: String,
    pub(crate) last_action: String,
    pub(crate) range_hint: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct RecentFilesTracker {
    entries: VecDeque<RecentFileEntry>,
    pending_compaction_id: Option<String>,
    last_hydrated_compaction_id: Option<String>,
}

impl RecentFilesTracker {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.pending_compaction_id = None;
        self.last_hydrated_compaction_id = None;
    }

    pub(crate) fn mark_compaction_pending(&mut self, compaction_id: String) {
        if self.last_hydrated_compaction_id.as_deref() != Some(compaction_id.as_str()) {
            self.pending_compaction_id = Some(compaction_id);
        }
    }

    pub(crate) fn pending_compaction_id(&self) -> Option<&str> {
        self.pending_compaction_id.as_deref().filter(|cid| {
            self.last_hydrated_compaction_id.as_deref() != Some(*cid)
        })
    }

    pub(crate) fn mark_hydrated(&mut self, compaction_id: &str) {
        if self.pending_compaction_id.as_deref() == Some(compaction_id) {
            self.pending_compaction_id = None;
        }
        self.last_hydrated_compaction_id = Some(compaction_id.to_string());
    }

    pub(crate) fn collect_recent_file_entries_blocking(
        cwd: &Path,
        path_policy: &PathPolicy,
        tool_name: &str,
        args: &serde_json::Map<String, serde_json::Value>,
        details: Option<&serde_json::Value>,
    ) -> Vec<RecentFileEntry> {
        let mut out = Vec::new();
        match tool_name {
            "read" => {
                if let Some(raw) = args.get("path").and_then(|v| v.as_str()) {
                    let offset = args.get("offset").and_then(|v| v.as_u64());
                    let limit = args.get("limit").and_then(|v| v.as_u64());
                    let range_hint = match (offset, limit) {
                        (Some(o), Some(l)) => {
                            Some(format!("L{o}-{}", o.saturating_add(l).saturating_sub(1)))
                        }
                        (Some(o), None) => Some(format!("L{o}+")),
                        (None, Some(l)) => Some(format!("L1-{l}")),
                        (None, None) => None,
                    };
                    if let Some(entry) =
                        resolve_recent_entry(cwd, path_policy, raw, "read", range_hint)
                    {
                        out.push(entry);
                    }
                }
            }
            "edit" | "write" => {
                if let Some(raw) = args.get("path").and_then(|v| v.as_str()) {
                    if let Some(entry) =
                        resolve_recent_entry(cwd, path_policy, raw, tool_name, None)
                    {
                        out.push(entry);
                    }
                }
            }
            "apply_patch" => {
                if let Some(files) = details
                    .and_then(|d| d.get("files"))
                    .and_then(|v| v.as_array())
                {
                    for item in files {
                        let op = item.get("op").and_then(|v| v.as_str()).unwrap_or("");
                        if op == "delete" {
                            continue;
                        }
                        if let Some(raw) = item.get("path").and_then(|v| v.as_str()) {
                            if let Some(entry) = resolve_recent_entry(
                                cwd,
                                path_policy,
                                raw,
                                "apply_patch",
                                None,
                            ) {
                                out.push(entry);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        out
    }

    pub(crate) fn push_entries(&mut self, entries: Vec<RecentFileEntry>) {
        for entry in entries {
            let norm_target = normalize_path_for_comparison(&entry.path);
            self.entries
                .retain(|e| normalize_path_for_comparison(&e.path) != norm_target);
            self.entries.push_front(entry);
            while self.entries.len() > MAX_RECENT_FILES {
                self.entries.pop_back();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn record_tool_call(
        &mut self,
        cwd: &Path,
        path_policy: &PathPolicy,
        tool_name: &str,
        args: &serde_json::Map<String, serde_json::Value>,
        details: Option<&serde_json::Value>,
    ) {
        let entries = Self::collect_recent_file_entries_blocking(
            cwd,
            path_policy,
            tool_name,
            args,
            details,
        );
        self.push_entries(entries);
    }

    pub(crate) fn snapshot_for_hydration(
        &self,
    ) -> Option<(String, Vec<RecentFileEntry>)> {
        let cid = self.pending_compaction_id()?.to_string();
        if self.entries.is_empty() {
            return None;
        }
        Some((cid, self.entries.iter().cloned().collect()))
    }
}

fn resolve_within_cwd(
    canon_cwd: &Path,
    path_policy: &PathPolicy,
    target: &Path,
) -> Option<(PathBuf, String, String)> {
    let canon_target = std::fs::canonicalize(target).ok()?;
    let norm_cwd = normalize_path_for_comparison(canon_cwd);
    let norm_target = normalize_path_for_comparison(&canon_target);
    if !norm_target.starts_with(&norm_cwd) {
        return None;
    }
    if path_policy.validate(&canon_target).is_err() {
        return None;
    }
    let clean_str = crate::settings::strip_windows_verbatim_prefix(
        &canon_target.to_string_lossy(),
    )
    .into_owned();
    if crate::tool_inspection::is_protected_resolved_path(&clean_str) {
        return None;
    }
    let clean_cwd_str = crate::settings::strip_windows_verbatim_prefix(
        &canon_cwd.to_string_lossy(),
    )
    .into_owned();
    Some((canon_target, clean_str, clean_cwd_str))
}

fn resolve_recent_entry(
    cwd: &Path,
    path_policy: &PathPolicy,
    raw_path: &str,
    action: &str,
    range_hint: Option<String>,
) -> Option<RecentFileEntry> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = Path::new(trimmed);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    let canon_cwd = std::fs::canonicalize(cwd).ok()?;
    let (canon_target, clean_str, clean_cwd_str) =
        resolve_within_cwd(&canon_cwd, path_policy, &joined)?;
    if !canon_target.is_file() {
        return None;
    }
    let rel = PathBuf::from(&clean_str)
        .strip_prefix(PathBuf::from(&clean_cwd_str))
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| clean_str.replace('\\', "/"));
    if rel.is_empty() {
        return None;
    }
    Some(RecentFileEntry {
        path: canon_target,
        rel_display: rel,
        last_action: action.to_string(),
        range_hint,
    })
}

pub(crate) const RECENT_FILES_HEADER: &str =
    "<recent_files>\nPost-compaction active working set (most recent first):\n";
const RECENT_FILES_FOOTER: &str = "\n</recent_files>";

pub(crate) fn build_manifest_blocking(
    cwd: &Path,
    trusted: bool,
    path_policy: &PathPolicy,
    sandbox_cfg: &mehh_sandbox::SandboxConfig,
    entries: &[RecentFileEntry],
) -> Option<String> {
    if !trusted || entries.is_empty() {
        return None;
    }
    let canon_cwd = std::fs::canonicalize(cwd).ok()?;

    let mut lines = Vec::new();
    for entry in entries {
        let Ok(meta) = std::fs::symlink_metadata(&entry.path) else {
            continue;
        };
        if crate::skills::is_link_metadata(&meta) || !meta.is_file() {
            continue;
        }
        let Some((canon_target, _clean_str, _)) =
            resolve_within_cwd(&canon_cwd, path_policy, &entry.path)
        else {
            continue;
        };
        let Ok(mut file) = std::fs::File::open(&canon_target) else {
            continue;
        };
        let mut buf = Vec::with_capacity(MAX_INSPECT_READ_BYTES);
        if file
            .by_ref()
            .take(MAX_INSPECT_READ_BYTES as u64)
            .read_to_end(&mut buf)
            .is_err()
        {
            continue;
        }
        if buf.contains(&0) {
            continue;
        }
        let text = match std::str::from_utf8(&buf) {
            Ok(s) => s,
            Err(e) if e.error_len().is_none() && e.valid_up_to() > 0 => {
                std::str::from_utf8(&buf[..e.valid_up_to()]).unwrap_or("")
            }
            Err(_) => continue,
        };
        let preview_lines = text.lines().count();
        let first_sig = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("//") && !l.starts_with('#'))
            .map(|l| {
                let s = if sandbox_cfg.redact_secrets {
                    mehh_sandbox::redact_secrets(l).0
                } else {
                    l.to_string()
                };
                mehh_ai::truncate_utf8_with_ellipsis(s, 72)
            })
            .unwrap_or_default();

        let mut item = format!("- {} ({}", entry.rel_display, entry.last_action);
        if let Some(ref rh) = entry.range_hint {
            item.push_str(", ");
            item.push_str(rh);
        }
        item.push_str(&format!(", ~{preview_lines}+ lines, {} bytes)", meta.len()));
        if !first_sig.is_empty() {
            item.push_str(": ");
            item.push_str(&first_sig);
        }
        lines.push(item);
    }

    if lines.is_empty() {
        return None;
    }

    let header = RECENT_FILES_HEADER;
    let footer = RECENT_FILES_FOOTER;
    let mut out = String::from(header);
    for line in lines {
        if out.len() + line.len() + 1 + footer.len() > MAX_RECENT_FILES_MANIFEST_BYTES {
            break;
        }
        if out.len() > header.len() {
            out.push('\n');
        }
        out.push_str(&line);
    }
    if out.len() == header.len() {
        return None;
    }
    out.push_str(footer);
    Some(out)
}

pub(crate) fn strip_recent_files_from_text(text: &str) -> Option<String> {
    let mut cur = text.to_string();
    let mut changed = false;
    while let Some(start) = cur.find(RECENT_FILES_HEADER) {
        let search_from = start + RECENT_FILES_HEADER.len();
        let Some(end_rel) = cur[search_from..].find("</recent_files>") else {
            break;
        };
        let end = search_from + end_rel + "</recent_files>".len();
        let before = cur[..start].trim_end_matches(['\r', '\n']);
        let after = cur[end..].trim_start_matches(['\r', '\n']);
        cur = match (before.is_empty(), after.is_empty()) {
            (true, true) => String::new(),
            (false, true) => before.to_string(),
            (true, false) => after.to_string(),
            (false, false) => format!("{before}\n\n{after}"),
        };
        changed = true;
    }
    changed.then_some(cur)
}

pub(crate) fn strip_recent_files_from_messages(messages: &[mehh_ai::Message]) -> Vec<mehh_ai::Message> {
    messages
        .iter()
        .map(|m| match m {
            mehh_ai::Message::User(u) => {
                let mut cloned = u.clone();
                match cloned.content {
                    mehh_ai::UserContent::Text(ref mut t) => {
                        if let Some(stripped) = strip_recent_files_from_text(t) {
                            *t = stripped;
                        }
                    }
                    mehh_ai::UserContent::Blocks(ref mut blocks) => {
                        for b in blocks.iter_mut() {
                            if let mehh_ai::UserContentBlock::Text(tc) = b {
                                if let Some(stripped) = strip_recent_files_from_text(&tc.text) {
                                    tc.text = stripped;
                                }
                            }
                        }
                        blocks.retain(|b| match b {
                            mehh_ai::UserContentBlock::Text(tc) => !tc.text.trim().is_empty(),
                            _ => true,
                        });
                    }
                }
                mehh_ai::Message::User(cloned)
            }
            mehh_ai::Message::ToolResult(tr) => {
                let mut cloned = tr.clone();
                for b in cloned.content.iter_mut() {
                    if let mehh_ai::ToolResultContentBlock::Text(tc) = b {
                        if let Some(stripped) = strip_recent_files_from_text(&tc.text) {
                            tc.text = stripped;
                        }
                    }
                }
                mehh_ai::Message::ToolResult(cloned)
            }
            other => other.clone(),
        })
        .collect()
}
