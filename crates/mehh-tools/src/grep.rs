use std::path::PathBuf;
use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::core::context::{self, PathPolicy};

#[derive(Debug, Clone)]
pub struct GrepTool {
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub sandbox_config: Option<crate::SharedSandboxConfig>,
}

impl GrepTool {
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

fn truncate_line(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        return s.to_string();
    }
    let idx = mehh_ai::byte_index_at_char(s, max_len);
    if idx < s.len() {
        format!("{}... [truncated]", &s[..idx])
    } else {
        s.to_string()
    }
}

fn count_matches_in_file(content: &str, re: &regex::Regex, limit: usize) -> usize {
    let mut match_count = 0usize;
    for raw_line in content.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if re.is_match(line) {
            match_count += 1;
            if match_count >= limit {
                break;
            }
        }
    }
    match_count
}

fn scan_content_for_mode(
    path_display: &str,
    content: &str,
    re: &regex::Regex,
    context: usize,
    output_mode: GrepOutputMode,
    remaining_limit: usize,
) -> (Vec<String>, usize, Vec<usize>) {
    match output_mode {
        GrepOutputMode::Content => {
            search_in_file(path_display, content, re, context, remaining_limit)
        }
        GrepOutputMode::FilesWithMatches => {
            let count = count_matches_in_file(content, re, 1);
            (Vec::new(), count, Vec::new())
        }
        GrepOutputMode::Count => {
            let count = count_matches_in_file(content, re, usize::MAX);
            (Vec::new(), count, Vec::new())
        }
    }
}

/// Returns (formatted lines, number of matches, and the exclusive end index in
/// `lines` for keeping `1..=match_count` matches). Cutting at `match_cut_ends[k - 1]`
/// preserves trailing context for the `k`-th match without leaking leading context
/// lines belonging to the dropped `(k + 1)`-th match.
fn search_in_file(
    path_display: &str,
    content: &str,
    re: &regex::Regex,
    context: usize,
    remaining_limit: usize,
) -> (Vec<String>, usize, Vec<usize>) {
    let mut match_cut_ends = Vec::new();

    if context == 0 {
        let mut output_lines = Vec::new();
        let mut match_count = 0usize;
        for (idx, raw_line) in content.split_inclusive('\n').enumerate() {
            let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
            let line = line.strip_suffix('\r').unwrap_or(line);
            if re.is_match(line) {
                match_count += 1;
                let line_num = idx + 1;
                let line_text = truncate_line(line, 500);
                output_lines.push(format!("{}:{}:{}", path_display, line_num, line_text));
                match_cut_ends.push(output_lines.len());
                if match_count >= remaining_limit {
                    break;
                }
            }
        }
        return (output_lines, match_count, match_cut_ends);
    }

    let mut before_buf: std::collections::VecDeque<(usize, &str)> =
        std::collections::VecDeque::with_capacity(context);
    let mut output_lines = Vec::new();
    let mut emitted_src_lines = Vec::new();
    let mut match_indices = Vec::new();
    let mut trailing_remaining = 0usize;

    for (idx, raw_line) in content.split_inclusive('\n').enumerate() {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);

        let is_match = match_indices.len() < remaining_limit && re.is_match(line);
        if is_match {
            while let Some((ctx_idx, ctx_line)) = before_buf.pop_front() {
                let line_text = truncate_line(ctx_line, 500);
                emitted_src_lines.push(ctx_idx);
                output_lines.push(format!("{}-{}-{}", path_display, ctx_idx + 1, line_text));
            }
            let line_text = truncate_line(line, 500);
            emitted_src_lines.push(idx);
            output_lines.push(format!("{}:{}:{}", path_display, idx + 1, line_text));
            match_indices.push(idx);
            trailing_remaining = context;
        } else if trailing_remaining > 0 {
            let line_text = truncate_line(line, 500);
            emitted_src_lines.push(idx);
            output_lines.push(format!("{}-{}-{}", path_display, idx + 1, line_text));
            trailing_remaining -= 1;
            if match_indices.len() >= remaining_limit && trailing_remaining == 0 {
                break;
            }
        } else {
            if match_indices.len() >= remaining_limit {
                break;
            }
            if before_buf.len() == context {
                before_buf.pop_front();
            }
            before_buf.push_back((idx, line));
        }
    }

    if match_indices.is_empty() {
        return (Vec::new(), 0, match_cut_ends);
    }

    let match_count = match_indices.len();

    for (k, &match_line) in match_indices.iter().enumerate() {
        let max_src = match_line.saturating_add(context);
        let upper_bound = match_indices
            .get(k + 1)
            .copied()
            .map_or(max_src, |next_m| max_src.min(next_m.saturating_sub(1)));
        let cut = emitted_src_lines.partition_point(|&src| src <= upper_bound);
        match_cut_ends.push(cut);
    }

    (output_lines, match_count, match_cut_ends)
}

enum BoundedGrepFile {
    Text(Vec<u8>),
    Binary,
    TooLarge,
}

const GREP_PROBE_BYTES: usize = 8 * 1024;

fn is_known_binary_extension(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    const BINARY_EXTS: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "ico", "pdf", "zip", "tar", "gz", "bz2", "xz", "7z",
        "wasm", "exe", "dll", "so", "dylib", "pdb", "o", "a", "rlib", "rmeta", "class", "jar",
        "pyc", "ttf", "otf", "woff", "woff2", "mp3", "mp4", "mov", "avi", "sqlite", "db", "bin",
    ];
    BINARY_EXTS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

fn read_grep_file_probed(path: &std::path::Path) -> std::io::Result<BoundedGrepFile> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut probe = [0u8; GREP_PROBE_BYTES];
    let mut probe_len = 0usize;
    while probe_len < GREP_PROBE_BYTES {
        match file.read(&mut probe[probe_len..]) {
            Ok(0) => break,
            Ok(n) => probe_len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if probe[..probe_len].contains(&0) {
        return Ok(BoundedGrepFile::Binary);
    }
    if probe_len < GREP_PROBE_BYTES {
        return Ok(BoundedGrepFile::Text(probe[..probe_len].to_vec()));
    }

    let cap = file
        .metadata()
        .map(|m| {
            m.len()
                .saturating_add(1)
                .min(GREP_MAX_FILE_BYTES.saturating_add(1)) as usize
        })
        .unwrap_or(GREP_PROBE_BYTES)
        .max(GREP_PROBE_BYTES);
    let mut buf = Vec::with_capacity(cap);
    buf.extend_from_slice(&probe[..probe_len]);
    let rem_cap = GREP_MAX_FILE_BYTES.saturating_sub(probe_len as u64).saturating_add(1);
    file.take(rem_cap).read_to_end(&mut buf)?;
    if buf.len() as u64 > GREP_MAX_FILE_BYTES {
        return Ok(BoundedGrepFile::TooLarge);
    }
    // Continue scanning bytes beyond the initial 8 KiB probe for NUL bytes.
    if buf[probe_len..].contains(&0) {
        return Ok(BoundedGrepFile::Binary);
    }
    Ok(BoundedGrepFile::Text(buf))
}

fn read_grep_file_bounded(path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
    match read_grep_file_probed(path)? {
        BoundedGrepFile::Text(b) => Ok(Some(b)),
        BoundedGrepFile::Binary => {
            // Preserve NUL marker for direct single-file invocations that report "appears to be binary".
            Ok(Some(vec![0]))
        }
        BoundedGrepFile::TooLarge => Ok(None),
    }
}

fn build_bytes_prefilter(
    pattern: &str,
    literal: bool,
    ignore_case: bool,
) -> Option<regex::bytes::Regex> {
    if pattern.is_empty() {
        return None;
    }
    let is_plain_literal = literal
        || !pattern.chars().any(|c| {
            matches!(
                c,
                '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
            )
        });
    if !is_plain_literal {
        return None;
    }
    regex::bytes::RegexBuilder::new(&regex::escape(pattern))
        .case_insensitive(ignore_case)
        .build()
        .ok()
}

const GREP_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const GREP_MAX_OUTPUT_BYTES: usize = 100 * 1024;
const GREP_MAX_FILES: usize = 20_000;
const GREP_MAX_LIMIT: u64 = 5_000;
const GREP_MAX_CONTEXT: u64 = 50;
const GREP_BATCH_SIZE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrepOutputMode {
    Content,
    FilesWithMatches,
    Count,
}

impl GrepOutputMode {
    fn from_param(raw: Option<&str>) -> Result<Self, String> {
        match raw {
            None | Some("content") => Ok(Self::Content),
            Some("files_with_matches") => Ok(Self::FilesWithMatches),
            Some("count") => Ok(Self::Count),
            Some(other) => Err(format!(
                "Invalid output_mode '{other}'; expected 'content', 'files_with_matches', or 'count'"
            )),
        }
    }
}

#[async_trait]
impl AgentTool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents for patterns (respects .gitignore). Use output_mode: \"files_with_matches\" to locate candidate files, \"count\" for per-file match counts, or \"content\" (default) with narrow 'path'/'glob' filters to inspect lines."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Search pattern (regex or literal string)"
                },
                "path": {
                    "type": "string",
                    "description": "Directory or file to search (default: current directory)"
                },
                "glob": {
                    "type": "string",
                    "description": "Filter files by glob pattern, e.g. '*.rs' or 'src/**/*.rs'"
                },
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_with_matches", "count"],
                    "description": "Output mode: 'content' (matching lines, default), 'files_with_matches' (unique matching file paths), or 'count' (per-file match counts)"
                },
                "ignoreCase": {
                    "type": "boolean",
                    "description": "Case-insensitive search (default: false)"
                },
                "literal": {
                    "type": "boolean",
                    "description": "Treat pattern as literal string instead of regex (default: false)"
                },
                "context": {
                    "type": "integer",
                    "description": "Number of lines to show before and after each match (default: 0)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of matches (or files for files_with_matches/count) to return (default: 100)"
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

        let pattern = params
            .get("pattern")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'pattern'".to_string())?;

        let search_path_str = params
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or(".")
            .to_string();

        let glob_str = params
            .get("glob")
            .and_then(|v| v.as_str());

        let ignore_case = params
            .get("ignoreCase")
            .filter(|v| !v.is_null())
            .or_else(|| params.get("ignore_case").filter(|v| !v.is_null()))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let literal = params
            .get("literal")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let context = params
            .get("context")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(GREP_MAX_CONTEXT) as usize;

        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(100)
            .clamp(1, GREP_MAX_LIMIT) as usize;

        let output_mode_raw = params
            .get("output_mode")
            .filter(|v| !v.is_null())
            .or_else(|| params.get("outputMode").filter(|v| !v.is_null()))
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| "Parameter 'output_mode' must be a string".to_string())
            })
            .transpose()?;
        let output_mode = GrepOutputMode::from_param(output_mode_raw)?;
        let effective_context = if output_mode == GrepOutputMode::Content {
            context
        } else {
            0
        };

        let regex_pattern = if literal {
            regex::escape(pattern)
        } else {
            pattern.to_string()
        };

        let re = regex::RegexBuilder::new(&regex_pattern)
            .case_insensitive(ignore_case)
            .build()
            .map_err(|e| format!("Invalid regex pattern '{}': {}", pattern, e))?;

        let glob_matcher = if let Some(g) = glob_str {
            let normalized = g.replace('\\', "/");
            let pat = if !normalized.contains('/') {
                format!("**/{normalized}")
            } else {
                normalized
            };
            // ignoreCase controls content matching only; filename globs stay
            // case-sensitive unless they spell out their own case.
            let glob = globset::GlobBuilder::new(&pat)
                .case_insensitive(false)
                .literal_separator(true)
                .build()
                .map_err(|e| format!("Invalid glob pattern '{}': {}", g, e))?;
            Some(glob.compile_matcher())
        } else {
            None
        };

        let bytes_prefilter = build_bytes_prefilter(pattern, literal, ignore_case);
        let target_path = self.resolve_path(&search_path_str)?;
        let explicit_protected = context::path_targets_protected_credential(&self.cwd, &target_path);
        let cwd = self.cwd.clone();
        let cancel_clone = cancel.clone();

        tokio::task::spawn_blocking(move || {
            if !target_path.exists() {
                return Err(format!("Path not found: {}", search_path_str));
            }

            let mut output_lines = Vec::new();
            let mut total_matches = 0usize;
            let mut total_bytes = 0usize;
            let mut byte_cap_reached = false;
            let mut file_cap_reached = false;
            let mut skipped_large_files = false;

            let push_lines = |lines: Vec<String>,
                              output_lines: &mut Vec<String>,
                              total_bytes: &mut usize,
                              byte_cap_reached: &mut bool| {
                for line in lines {
                    let add_bytes = line.len().saturating_add(1);
                    if total_bytes.saturating_add(add_bytes) > GREP_MAX_OUTPUT_BYTES {
                        *byte_cap_reached = true;
                        break;
                    }
                    *total_bytes += add_bytes;
                    output_lines.push(line);
                }
            };

            if target_path.is_file() {
                if cancel_clone.is_cancelled() {
                    return Err("Tool execution cancelled".to_string());
                }
                let meta = std::fs::metadata(&target_path)
                    .map_err(|e| format!("Failed to stat {}: {}", search_path_str, e))?;
                if meta.len() > GREP_MAX_FILE_BYTES {
                    return Err(format!(
                        "File {} exceeds maximum searchable size of {} bytes",
                        search_path_str, GREP_MAX_FILE_BYTES
                    ));
                }
                // Check the whole bounded file for NUL bytes, not just the
                // first 1 KB: a NUL past byte 1024 still means it is binary.
                let bytes = match read_grep_file_bounded(&target_path)
                    .map_err(|e| format!("Failed to read {}: {}", search_path_str, e))?
                {
                    Some(b) => b,
                    None => {
                        return Err(format!(
                            "File {} exceeds maximum searchable size of {} bytes",
                            search_path_str, GREP_MAX_FILE_BYTES
                        ));
                    }
                };
                if bytes.contains(&0) {
                    return Err(format!("File {} appears to be binary", search_path_str));
                }
                let content = std::str::from_utf8(&bytes)
                    .map_err(|_| format!("File {} is not valid UTF-8 text", search_path_str))?;
                let rel_display = context::display_relative_path(&target_path, &cwd);
                let file_match_limit = match output_mode {
                    GrepOutputMode::Content => limit,
                    GrepOutputMode::FilesWithMatches => 1,
                    GrepOutputMode::Count => usize::MAX,
                };
                let (lines, count, _) = scan_content_for_mode(
                    &rel_display,
                    content,
                    &re,
                    effective_context,
                    output_mode,
                    file_match_limit,
                );
                if count > 0 {
                    match output_mode {
                        GrepOutputMode::Content => {
                            push_lines(lines, &mut output_lines, &mut total_bytes, &mut byte_cap_reached);
                            total_matches += count;
                        }
                        GrepOutputMode::FilesWithMatches => {
                            push_lines(
                                vec![rel_display],
                                &mut output_lines,
                                &mut total_bytes,
                                &mut byte_cap_reached,
                            );
                            total_matches += 1;
                        }
                        GrepOutputMode::Count => {
                            push_lines(
                                vec![format!("{rel_display}:{count}")],
                                &mut output_lines,
                                &mut total_bytes,
                                &mut byte_cap_reached,
                            );
                            total_matches += 1;
                        }
                    }
                }
            } else {
                let mut walker = ignore::WalkBuilder::new(&target_path);
                walker.hidden(false);
                walker.git_ignore(true);
                walker.require_git(false);
                walker.sort_by_file_name(|a, b| a.cmp(b));
                walker.filter_entry(move |e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let Some(name) = e.file_name().to_str() else {
                        return true;
                    };
                    if name == ".git" {
                        return false;
                    }
                    explicit_protected || !context::is_protected_credential_name(name)
                });

                // Walk in deterministic (sorted) order and scan lazily in
                // bounded waves of `GREP_BATCH_SIZE` so early match/byte limits
                // stop walking the tree immediately.
                struct WalkCursor<'a> {
                    walk_iter: ignore::Walk,
                    target_path: &'a std::path::Path,
                    glob_matcher: Option<&'a globset::GlobMatcher>,
                    cancel: &'a CancellationToken,
                    files_queued: usize,
                    walk_done: bool,
                    file_cap_reached: bool,
                    skipped_large_files: bool,
                }
                impl WalkCursor<'_> {
                    fn next_wave(&mut self, out: &mut Vec<(PathBuf, String)>) -> Result<(), String> {
                        out.clear();
                        while !self.walk_done && out.len() < GREP_BATCH_SIZE {
                            if self.cancel.is_cancelled() {
                                return Err("Tool execution cancelled".to_string());
                            }
                            let Some(entry_res) = self.walk_iter.next() else {
                                self.walk_done = true;
                                break;
                            };
                            let entry = match entry_res {
                                Ok(e) => e,
                                Err(_) => continue,
                            };
                            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                                continue;
                            }

                            let file_path = entry.path();
                            if is_known_binary_extension(file_path) {
                                continue;
                            }
                            // glob is relative to the requested search path, not cwd.
                            let rel_path =
                                file_path.strip_prefix(self.target_path).unwrap_or(file_path);
                            let mut rel_path_str_opt = None;
                            if let Some(matcher) = self.glob_matcher {
                                let rel_s = rel_path.to_string_lossy().replace('\\', "/");
                                let file_name = file_path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("");
                                if !matcher.is_match(&rel_s) && !matcher.is_match(file_name) {
                                    continue;
                                }
                                rel_path_str_opt = Some(rel_s);
                            }
                            if let Ok(meta) = entry.metadata() {
                                if meta.len() > GREP_MAX_FILE_BYTES {
                                    self.skipped_large_files = true;
                                    continue;
                                }
                            }

                            let rel_path_str = rel_path_str_opt
                                .unwrap_or_else(|| rel_path.to_string_lossy().replace('\\', "/"));
                            out.push((file_path.to_path_buf(), rel_path_str));
                            self.files_queued += 1;
                            if self.files_queued >= GREP_MAX_FILES {
                                self.file_cap_reached = true;
                                self.walk_done = true;
                                break;
                            }
                        }
                        Ok(())
                    }
                }

                let mut cursor = WalkCursor {
                    walk_iter: walker.build(),
                    target_path: &target_path,
                    glob_matcher: glob_matcher.as_ref(),
                    cancel: &cancel_clone,
                    files_queued: 0,
                    walk_done: false,
                    file_cap_reached: false,
                    skipped_large_files: false,
                };

                let mut wave: Vec<(PathBuf, String)> = Vec::with_capacity(GREP_BATCH_SIZE);
                cursor.next_wave(&mut wave)?;

                let max_threads = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1);
                let num_workers = if cursor.walk_done {
                    max_threads.min(wave.len()).min(GREP_BATCH_SIZE)
                } else {
                    max_threads.min(GREP_BATCH_SIZE)
                };
                let saw_large_in_read = std::sync::atomic::AtomicBool::new(false);

                let scan_one = |file_path: &std::path::Path,
                                display: &str,
                                batch_limit: usize|
                 -> Option<(Vec<String>, usize, Vec<usize>)> {
                    // Probe the first 8 KiB first for NUL bytes, then still scan the remaining
                    // bounded bytes for NUL past byte 8 KiB.
                    let bytes = match read_grep_file_probed(file_path) {
                        Ok(BoundedGrepFile::Text(b)) => b,
                        Ok(BoundedGrepFile::TooLarge) => {
                            saw_large_in_read.store(true, std::sync::atomic::Ordering::Relaxed);
                            return None;
                        }
                        Ok(BoundedGrepFile::Binary) | Err(_) => return None,
                    };
                    if let Some(ref prefilter) = bytes_prefilter {
                        if !prefilter.is_match(&bytes) {
                            return None;
                        }
                    }
                    let content = std::str::from_utf8(&bytes).ok()?;
                    Some(scan_content_for_mode(
                        display,
                        content,
                        &re,
                        effective_context,
                        output_mode,
                        batch_limit,
                    ))
                };

                if num_workers <= 1 {
                    while !wave.is_empty() {
                        if cancel_clone.is_cancelled() {
                            return Err("Tool execution cancelled".to_string());
                        }
                        if byte_cap_reached || total_matches >= limit {
                            break;
                        }
                        for (file_path, display) in &wave {
                            if cancel_clone.is_cancelled() {
                                return Err("Tool execution cancelled".to_string());
                            }
                            if byte_cap_reached || total_matches >= limit {
                                break;
                            }
                            let remaining = limit.saturating_sub(total_matches);
                            if remaining == 0 {
                                break;
                            }
                            let batch_limit = match output_mode {
                                GrepOutputMode::Content => remaining,
                                GrepOutputMode::FilesWithMatches => 1,
                                GrepOutputMode::Count => usize::MAX,
                            };
                            let Some((mut lines, count, match_cut_ends)) =
                                scan_one(file_path, display, batch_limit)
                            else {
                                continue;
                            };
                            match output_mode {
                                GrepOutputMode::Content => {
                                    let keep = remaining.min(count);
                                    if keep > 0 {
                                        let cut = match_cut_ends
                                            .get(keep - 1)
                                            .copied()
                                            .unwrap_or(lines.len());
                                        lines.truncate(cut);
                                        push_lines(
                                            lines,
                                            &mut output_lines,
                                            &mut total_bytes,
                                            &mut byte_cap_reached,
                                        );
                                        total_matches += keep;
                                    }
                                }
                                GrepOutputMode::FilesWithMatches => {
                                    if count > 0 {
                                        push_lines(
                                            vec![display.clone()],
                                            &mut output_lines,
                                            &mut total_bytes,
                                            &mut byte_cap_reached,
                                        );
                                        total_matches += 1;
                                    }
                                }
                                GrepOutputMode::Count => {
                                    if count > 0 {
                                        push_lines(
                                            vec![format!("{display}:{count}")],
                                            &mut output_lines,
                                            &mut total_bytes,
                                            &mut byte_cap_reached,
                                        );
                                        total_matches += 1;
                                    }
                                }
                            }
                        }
                        if byte_cap_reached || total_matches >= limit || cursor.walk_done {
                            break;
                        }
                        cursor.next_wave(&mut wave)?;
                    }
                } else {
                    use std::sync::atomic::{AtomicUsize, Ordering};
                    use std::sync::{Condvar, Mutex, RwLock};

                    struct WaveCoord {
                        wave_id: u64,
                        wave_len: usize,
                        wave_limit: usize,
                        stop: bool,
                        done_in_wave: usize,
                        panicked: bool,
                        active_workers: usize,
                    }

                    struct CoordStopGuard<'a> {
                        state: &'a (Mutex<WaveCoord>, Condvar),
                    }
                    impl Drop for CoordStopGuard<'_> {
                        fn drop(&mut self) {
                            let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
                            guard.stop = true;
                            self.state.1.notify_all();
                        }
                    }

                    struct WorkerGuard<'a> {
                        state: &'a (Mutex<WaveCoord>, Condvar),
                    }
                    impl Drop for WorkerGuard<'_> {
                        fn drop(&mut self) {
                            let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
                            guard.active_workers = guard.active_workers.saturating_sub(1);
                            if std::thread::panicking() {
                                guard.panicked = true;
                                guard.stop = true;
                            }
                            self.state.1.notify_all();
                        }
                    }

                    let shared_wave: RwLock<Vec<(PathBuf, String)>> = RwLock::new(Vec::new());
                    let next_idx = AtomicUsize::new(0);
                    let per_file: Vec<Mutex<Option<(Vec<String>, usize, Vec<usize>)>>> =
                        (0..GREP_BATCH_SIZE).map(|_| Mutex::new(None)).collect();
                    let coord = (
                        Mutex::new(WaveCoord {
                            wave_id: 0,
                            wave_len: 0,
                            wave_limit: 0,
                            stop: false,
                            done_in_wave: 0,
                            panicked: false,
                            active_workers: 0,
                        }),
                        Condvar::new(),
                    );

                    let mut cancelled_mid_scan = false;
                    let mut worker_panicked = false;
                    std::thread::scope(|scope| {
                        // Declare `handles` before `coord_guard` so on any unwind `coord_guard`
                        // drops first and wakes/stops workers before scope teardown.
                        let mut handles = Vec::with_capacity(num_workers);
                        let coord_guard = CoordStopGuard { state: &coord };
                        for _ in 0..num_workers {
                            {
                                let mut guard = coord.0.lock().unwrap_or_else(|e| e.into_inner());
                                guard.active_workers += 1;
                            }
                            let worker_guard = WorkerGuard { state: &coord };
                            handles.push(scope.spawn(|| {
                                let _worker_guard = worker_guard;
                                let mut seen_wave = 0u64;
                                loop {
                                    let (wl, blimit) = {
                                        let mut guard =
                                            coord.0.lock().unwrap_or_else(|e| e.into_inner());
                                        while !guard.stop && guard.wave_id == seen_wave {
                                            guard = coord
                                                .1
                                                .wait(guard)
                                                .unwrap_or_else(|e| e.into_inner());
                                        }
                                        if guard.stop {
                                            break;
                                        }
                                        seen_wave = guard.wave_id;
                                        (guard.wave_len, guard.wave_limit)
                                    };
                                    let wave_guard =
                                        shared_wave.read().unwrap_or_else(|e| e.into_inner());
                                    loop {
                                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                        if idx >= wl || cancel_clone.is_cancelled() {
                                            break;
                                        }
                                        let (ref file_path, ref display) = wave_guard[idx];
                                        let res = scan_one(file_path, display, blimit);
                                        *per_file[idx].lock().unwrap_or_else(|e| e.into_inner()) =
                                            res;
                                    }
                                    drop(wave_guard);
                                    let mut guard =
                                        coord.0.lock().unwrap_or_else(|e| e.into_inner());
                                    guard.done_in_wave += 1;
                                    if guard.done_in_wave >= guard.active_workers || guard.panicked
                                    {
                                        coord.1.notify_all();
                                    }
                                }
                            }));
                        }

                        while !wave.is_empty() {
                            if cancel_clone.is_cancelled() {
                                cancelled_mid_scan = true;
                                break;
                            }
                            if byte_cap_reached || total_matches >= limit {
                                break;
                            }
                            let wl = wave.len();
                            {
                                let mut dst =
                                    shared_wave.write().unwrap_or_else(|e| e.into_inner());
                                std::mem::swap(&mut *dst, &mut wave);
                            }
                            for slot in &per_file[..wl] {
                                *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            }
                            next_idx.store(0, Ordering::Release);

                            let expected_workers = {
                                let mut guard = coord.0.lock().unwrap_or_else(|e| e.into_inner());
                                if guard.panicked {
                                    worker_panicked = true;
                                    break;
                                }
                                guard.wave_len = wl;
                                guard.wave_limit = match output_mode {
                                    GrepOutputMode::Content => limit.saturating_sub(total_matches),
                                    GrepOutputMode::FilesWithMatches => 1,
                                    GrepOutputMode::Count => usize::MAX,
                                };
                                guard.done_in_wave = 0;
                                guard.wave_id += 1;
                                coord.1.notify_all();
                                guard.active_workers
                            };

                            {
                                let mut guard = coord.0.lock().unwrap_or_else(|e| e.into_inner());
                                while !guard.panicked
                                    && !guard.stop
                                    && guard.done_in_wave < expected_workers
                                    && guard.done_in_wave < guard.active_workers
                                {
                                    guard =
                                        coord.1.wait(guard).unwrap_or_else(|e| e.into_inner());
                                }
                                if guard.panicked {
                                    worker_panicked = true;
                                    break;
                                }
                            }

                            if cancel_clone.is_cancelled() {
                                cancelled_mid_scan = true;
                                break;
                            }

                            let wave_guard =
                                shared_wave.read().unwrap_or_else(|e| e.into_inner());
                            for (idx, slot) in per_file[..wl].iter().enumerate() {
                                if byte_cap_reached {
                                    break;
                                }
                                let result = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                                let Some((mut lines, count, match_cut_ends)) = result else {
                                    continue;
                                };
                                let remaining = limit.saturating_sub(total_matches);
                                if remaining == 0 {
                                    break;
                                }
                                match output_mode {
                                    GrepOutputMode::Content => {
                                        // `remaining` counts matches, not formatted lines: cut right
                                        // after the last kept match's context so dropped matches do
                                        // not leak leading context rows.
                                        let keep = remaining.min(count);
                                        if keep > 0 {
                                            let cut = match_cut_ends
                                                .get(keep - 1)
                                                .copied()
                                                .unwrap_or(lines.len());
                                            lines.truncate(cut);
                                            push_lines(
                                                lines,
                                                &mut output_lines,
                                                &mut total_bytes,
                                                &mut byte_cap_reached,
                                            );
                                            total_matches += keep;
                                        }
                                    }
                                    GrepOutputMode::FilesWithMatches => {
                                        if count > 0 {
                                            push_lines(
                                                vec![wave_guard[idx].1.clone()],
                                                &mut output_lines,
                                                &mut total_bytes,
                                                &mut byte_cap_reached,
                                            );
                                            total_matches += 1;
                                        }
                                    }
                                    GrepOutputMode::Count => {
                                        if count > 0 {
                                            push_lines(
                                                vec![format!("{}:{count}", wave_guard[idx].1)],
                                                &mut output_lines,
                                                &mut total_bytes,
                                                &mut byte_cap_reached,
                                            );
                                            total_matches += 1;
                                        }
                                    }
                                }
                            }
                            drop(wave_guard);

                            if byte_cap_reached || total_matches >= limit || cursor.walk_done {
                                break;
                            }
                            if cursor.next_wave(&mut wave).is_err() {
                                cancelled_mid_scan = true;
                                break;
                            }
                        }

                        // Stop workers and explicitly join every handle so worker panics are
                        // converted into `worker_panicked = true` rather than unwinding `scope`.
                        drop(coord_guard);
                        for handle in handles {
                            if handle.join().is_err() {
                                worker_panicked = true;
                            }
                        }
                    });

                    if worker_panicked {
                        return Err("Grep worker thread panicked".to_string());
                    }
                    if cancelled_mid_scan {
                        return Err("Tool execution cancelled".to_string());
                    }
                }
                file_cap_reached = cursor.file_cap_reached;
                skipped_large_files = cursor.skipped_large_files
                    || saw_large_in_read.load(std::sync::atomic::Ordering::Relaxed);
            }

            if total_matches == 0 {
                return Ok(AgentToolResult::text("No matches found"));
            }

            let mut output = output_lines.join("\n");
            if byte_cap_reached {
                output.push_str(&format!(
                    "\n\n[Output truncated at {} byte limit] Narrow with 'path', 'glob', or output_mode: \"files_with_matches\".",
                    GREP_MAX_OUTPUT_BYTES
                ));
            } else if total_matches >= limit {
                match output_mode {
                    GrepOutputMode::Content => output.push_str(&format!(
                        "\n\n[Reached limit of {} matches] Narrow with 'path', 'glob', or output_mode: \"files_with_matches\".",
                        limit
                    )),
                    GrepOutputMode::FilesWithMatches | GrepOutputMode::Count => output.push_str(&format!(
                        "\n\n[Reached limit of {} files] Narrow with 'path', 'glob', or a more specific 'pattern'.",
                        limit
                    )),
                }
            }
            if file_cap_reached {
                output.push_str(&format!(
                    "\n\n[Stopped after {} files; later files were not searched] Narrow with 'path' or 'glob'.",
                    GREP_MAX_FILES
                ));
            }
            if skipped_large_files {
                output.push_str(&format!(
                    "\n\n[Skipped files larger than {} bytes]",
                    GREP_MAX_FILE_BYTES
                ));
            }

            Ok(AgentToolResult::text(output))
        })
        .await
        .map_err(|e| format!("Grep task failed: {e}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_grep_skips_git_dir_and_honors_cancel() {
        let dir = crate::TempTestDir::new("grep_git");
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("config"), "needle_in_git").unwrap();
        std::fs::write(dir.path().join("src.rs"), "needle_in_src").unwrap();

        let tool = GrepTool::new(dir.path().to_path_buf());
        let params = json!({ "pattern": "needle" })
            .as_object()
            .unwrap()
            .clone();
        let res = tool
            .execute("tc", params.clone(), CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("needle_in_src"));
        assert!(!txt.contains("needle_in_git"));

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(tool.execute("tc2", params, cancelled, None).await.is_err());
    }

    #[tokio::test]
    async fn test_grep_single_file_rejects_nul_beyond_first_kb() {
        let dir = crate::TempTestDir::new("grep_binary_nul_file");
        let mut data = vec![b' '; 2000];
        data.push(0);
        data.extend_from_slice(b"needle\n");
        std::fs::write(dir.path().join("data.txt"), &data).unwrap();

        let tool = GrepTool::new(dir.path().to_path_buf());
        let params = json!({ "pattern": "needle", "path": "data.txt" })
            .as_object()
            .unwrap()
            .clone();
        let err = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("appears to be binary"),
            "a NUL past byte 1024 must still be detected: {err}"
        );
    }

    #[tokio::test]
    async fn test_grep_directory_skips_nul_beyond_first_kb() {
        let dir = crate::TempTestDir::new("grep_binary_nul_dir");
        let mut data = vec![b' '; 2000];
        data.push(0);
        data.extend_from_slice(b"needle\n");
        std::fs::write(dir.path().join("binary.txt"), &data).unwrap();
        std::fs::write(dir.path().join("clean.txt"), "nothing relevant here\n").unwrap();

        let tool = GrepTool::new(dir.path().to_path_buf());
        let params = json!({ "pattern": "needle" }).as_object().unwrap().clone();
        let res = tool
            .execute("tc", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert_eq!(
            txt, "No matches found",
            "binary file must be skipped: {txt}"
        );
    }

    #[tokio::test]
    async fn test_grep_skips_protected_credentials_unless_explicitly_targeted() {
        let dir = crate::TempTestDir::new("grep_protected");
        std::fs::create_dir_all(dir.path().join(".mehh")).unwrap();
        std::fs::create_dir_all(dir.path().join(".ssh")).unwrap();
        std::fs::write(dir.path().join(".mehh/secret.txt"), "token_value\n").unwrap();
        std::fs::write(dir.path().join(".ssh/id_rsa"), "token_value\n").unwrap();
        std::fs::write(dir.path().join(".env"), "API_KEY=token_value\n").unwrap();
        std::fs::write(dir.path().join(".env.local"), "API_KEY=token_value\n").unwrap();
        std::fs::write(dir.path().join("auth.json"), "token_value\n").unwrap();
        std::fs::write(dir.path().join("mcp-auth.json"), "token_value\n").unwrap();
        std::fs::write(dir.path().join("trust.json"), "token_value\n").unwrap();
        std::fs::write(dir.path().join("src.rs"), "let s = \"token_value\";\n").unwrap();

        let tool = GrepTool::new(dir.path().to_path_buf());
        let params = json!({ "pattern": "token_value" })
            .as_object()
            .unwrap()
            .clone();
        let res = tool
            .execute("tc1", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("src.rs"), "expected src.rs in: {txt}");
        for hidden in [".mehh", ".ssh", ".env", "auth.json", "mcp-auth.json", "trust.json"] {
            assert!(!txt.contains(hidden), "must not leak {hidden}: {txt}");
        }

        // Explicitly targeting .mehh or .env must still work.
        let explicit_dir = json!({ "pattern": "token_value", "path": ".mehh" })
            .as_object()
            .unwrap()
            .clone();
        let res_dir = tool
            .execute("tc2", explicit_dir, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt_dir = match &res_dir.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt_dir.contains("secret.txt"), "got: {txt_dir}");

        let explicit_file = json!({ "pattern": "token_value", "path": ".env" })
            .as_object()
            .unwrap()
            .clone();
        let res_file = tool
            .execute("tc3", explicit_file, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt_file = match &res_file.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt_file.contains("API_KEY=token_value"), "got: {txt_file}");
    }

    #[tokio::test]
    async fn test_grep_clamps_limits_and_stops_across_batches() {
        let dir = crate::TempTestDir::new("grep_batches");
        for i in 0..80 {
            std::fs::write(
                dir.path().join(format!("file_{i:03}.txt")),
                format!("before\nneedle_match_{i}\nafter\n"),
            )
            .unwrap();
        }
        let tool = GrepTool::new(dir.path().to_path_buf());
        let params = json!({
            "pattern": "needle_match_",
            "limit": 5,
            "context": 999_999
        })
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
        assert!(txt.contains("[Reached limit of 5 matches]"), "got: {txt}");

        let big_limit = json!({
            "pattern": "needle_match_",
            "limit": 999_999_999u64
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(tool
            .execute("tc2", big_limit, CancellationToken::new(), None)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn test_grep_context_limit_does_not_leak_dropped_match_leading_context() {
        let dir = crate::TempTestDir::new("grep_ctx_cut");
        std::fs::write(dir.path().join("a.txt"), "hit_one\n").unwrap();
        std::fs::write(
            dir.path().join("b.txt"),
            "b_l1\nb_hit_two\nb_after_two\nfiller1\nfiller2\nfiller3\ndropped_leading_ctx\nb_hit_three\n",
        )
        .unwrap();

        let tool = GrepTool::new(dir.path().to_path_buf());
        let params = json!({
            "pattern": "hit_",
            "limit": 2,
            "context": 1
        })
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
        assert!(txt.contains("b_hit_two"), "got: {txt}");
        assert!(txt.contains("b_after_two"), "trailing ctx of kept match missing: {txt}");
        assert!(
            !txt.contains("dropped_leading_ctx"),
            "leading context of dropped match leaked: {txt}"
        );
        assert!(!txt.contains("b_hit_three"), "dropped match leaked: {txt}");
    }

    #[tokio::test]
    async fn test_grep_ignores_null_ignore_case_alias() {
        let dir = crate::TempTestDir::new("grep_null_alias");
        std::fs::write(dir.path().join("case.txt"), "HelloWorld\n").unwrap();

        let tool = GrepTool::new(dir.path().to_path_buf());
        let params = json!({
            "pattern": "helloworld",
            "ignoreCase": null,
            "ignore_case": true
        })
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
        assert!(txt.contains("HelloWorld"), "got: {txt}");
    }

    #[test]
    fn test_grep_trailing_newline_does_not_create_phantom_empty_line() {
        let re = regex::Regex::new("^$").unwrap();
        let (lines_no_ctx, count_no_ctx, _) = search_in_file("f.txt", "a\nb\n", &re, 0, 10);
        assert_eq!(count_no_ctx, 0, "unexpected matches: {lines_no_ctx:?}");

        let (lines_ctx, count_ctx, _) = search_in_file("f.txt", "a\nb\n", &regex::Regex::new("b").unwrap(), 1, 10);
        assert_eq!(count_ctx, 1);
        assert_eq!(
            lines_ctx,
            vec!["f.txt-1-a".to_string(), "f.txt:2:b".to_string()],
            "trailing newline must not emit phantom empty line 3"
        );
    }

    #[test]
    fn grep_context_ring_buffer_merges_overlapping_ranges_and_preserves_truncation() {
        let content = "\
line1\r
line2\r
hit_one\r
line4\r
hit_two\r
line6\r
line7\r
line8\r
line9\r
line10\r
dropped_ctx_before\r
hit_three\r
line13\r
";
        let re = regex::Regex::new("hit_").unwrap();
        let (lines, count, cuts) = search_in_file("f.txt", content, &re, 2, 2);
        assert_eq!(count, 2);
        assert_eq!(cuts.len(), 2);
        // Range for hit_one (3 -> 1..=5) merges cleanly with hit_two (5 -> 3..=7): lines 1..=7 once each.
        assert_eq!(
            lines,
            vec![
                "f.txt-1-line1".to_string(),
                "f.txt-2-line2".to_string(),
                "f.txt:3:hit_one".to_string(),
                "f.txt-4-line4".to_string(),
                "f.txt:5:hit_two".to_string(),
                "f.txt-6-line6".to_string(),
                "f.txt-7-line7".to_string(),
            ]
        );
        // Cut after hit_one stops at line 4 (one before hit_two on line 5).
        assert_eq!(&lines[..cuts[0]], &lines[..4]);
        // Cut after hit_two stops at line 7 (no dropped_ctx_before or hit_three).
        assert_eq!(&lines[..cuts[1]], &lines[..7]);
    }

    #[tokio::test]
    async fn grep_skips_binary_extensions_probes_8k_and_detects_late_nul_with_prefilter() {
        let dir = crate::TempTestDir::new("grep_8k_probe");
        // Known binary extension with matchable bytes inside must be skipped in dir walk.
        std::fs::write(dir.path().join("image.png"), b"needle inside binary ext").unwrap();
        // File with NUL inside first 8 KiB
        let mut early_nul = vec![b'a'; 1024];
        early_nul.push(0);
        early_nul.extend_from_slice(b"needle after early nul");
        std::fs::write(dir.path().join("early_nul.txt"), &early_nul).unwrap();
        // File with NUL AFTER 8 KiB (byte 10,000) must also be skipped
        let mut late_nul = vec![b'b'; 10_000];
        late_nul.push(0);
        late_nul.extend_from_slice(b"needle after late nul");
        std::fs::write(dir.path().join("late_nul.txt"), &late_nul).unwrap();
        // Clean text file matching case-insensitively
        std::fs::write(dir.path().join("ok.rs"), "fn NeedLe_hit() {}\n").unwrap();

        let tool = GrepTool::new(dir.path().to_path_buf());
        let params = json!({ "pattern": "needle", "ignoreCase": true })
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
        assert_eq!(txt, "ok.rs:1:fn NeedLe_hit() {}");
    }

    #[tokio::test]
    async fn grep_unicode_ignore_case_literal_prefilter_matches_non_ascii() {
        let dir = crate::TempTestDir::new("grep_unicode_prefilter");
        std::fs::write(dir.path().join("u.txt"), "prefix CAF\u{00c9} suffix\n").unwrap();
        std::fs::write(dir.path().join("miss.txt"), "prefix latte suffix\n").unwrap();

        let tool = GrepTool::new(dir.path().to_path_buf());
        let params = json!({ "pattern": "caf\u{00e9}", "ignoreCase": true, "literal": true })
            .as_object()
            .unwrap()
            .clone();
        let res = tool
            .execute("tc_u", params, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert_eq!(txt, "u.txt:1:prefix CAF\u{00c9} suffix");
    }

    #[tokio::test]
    async fn grep_output_mode_supports_files_with_matches_full_file_count_and_narrowing_hints() {
        let dir = crate::TempTestDir::new("grep_output_mode");
        std::fs::write(
            dir.path().join("a.rs"),
            "alpha hit\nbeta\nalpha hit\nalpha hit\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("b.rs"), "alpha hit\n").unwrap();
        std::fs::write(dir.path().join("c.rs"), "alpha hit\nalpha hit\n").unwrap();

        let tool = GrepTool::new(dir.path().to_path_buf());

        // 1. files_with_matches returns unique paths capped by limit, with narrowing hint after ']'.
        let files_params = json!({
            "pattern": "alpha hit",
            "output_mode": "files_with_matches",
            "limit": 2
        })
        .as_object()
        .unwrap()
        .clone();
        let files_res = tool
            .execute("tc_files", files_params, CancellationToken::new(), None)
            .await
            .unwrap();
        let files_txt = match &files_res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        let first_lines: Vec<&str> = files_txt.lines().take(2).collect();
        assert_eq!(first_lines, vec!["a.rs", "b.rs"], "got: {files_txt}");
        assert!(
            files_txt.contains("]") && files_txt.contains("Narrow"),
            "expected narrowing hint after notice: {files_txt}"
        );

        // 2. count mode must scan full files (a.rs has 3 matches even with limit=2 files).
        let count_params = json!({
            "pattern": "alpha hit",
            "output_mode": "count",
            "limit": 2
        })
        .as_object()
        .unwrap()
        .clone();
        let count_res = tool
            .execute("tc_count", count_params, CancellationToken::new(), None)
            .await
            .unwrap();
        let count_txt = match &count_res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(
            count_txt.starts_with("a.rs:3\nb.rs:1"),
            "count mode must count all matches in file: {count_txt}"
        );

        // 3. Invalid output_mode returns an explicit error.
        let bad_params = json!({
            "pattern": "alpha",
            "output_mode": "bogus"
        })
        .as_object()
        .unwrap()
        .clone();
        let err = tool
            .execute("tc_bad", bad_params, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(err.contains("output_mode"), "got: {err}");
    }
}
