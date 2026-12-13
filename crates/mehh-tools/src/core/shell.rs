use std::future::pending;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::time::{Duration, Instant};

use mehh_agent::AgentToolUpdateCallback;
use serde_json::{Map, Value};
use tokio::time::Sleep;
use tokio_util::sync::CancellationToken;

use super::output::{floor_char_boundary, RollingBytes};

pub(crate) const CHUNK_READ_SIZE: usize = 4096;
pub(crate) const MAX_STREAMING_PREVIEW_BYTES: usize = 256 * 1024;
pub(crate) const UPDATE_THROTTLE: Duration = Duration::from_millis(100);
pub(crate) const MAX_OUTPUT_CHARS: usize = 30_000;
pub(crate) const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub(crate) const MAX_TIMEOUT_MS: u64 = 600_000;
const PIPE_GRACE: Duration = Duration::from_millis(500);
const MAX_POST_EXIT_GRACE: Duration = Duration::from_secs(5);

pub(crate) const UTF8_OUTPUT_PREFIX: &str =
    "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";
pub(crate) const WINDOWS_POWERSHELL_EXIT_SUFFIX: &str =
    "\n;\nif ($?) { exit 0 }\nif (($LASTEXITCODE -eq 0) -and (\"$($Error[0].FullyQualifiedErrorId)\" -like \"NativeCommandError*\")) { exit 0 }\nif ($LASTEXITCODE) { exit $LASTEXITCODE } else { exit 1 }";

fn parse_timeout_value(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(if n == 0 {
            DEFAULT_TIMEOUT_MS
        } else {
            n.min(MAX_TIMEOUT_MS)
        });
    }
    if let Some(n) = v.as_i64() {
        return Some(if n <= 0 {
            DEFAULT_TIMEOUT_MS
        } else {
            (n as u64).min(MAX_TIMEOUT_MS)
        });
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() {
            if f <= 0.0 {
                return Some(DEFAULT_TIMEOUT_MS);
            }
            return Some((f as u64).clamp(1, MAX_TIMEOUT_MS));
        }
    }
    None
}

/// Timeouts are unambiguous milliseconds. `timeoutMs` is an explicit alias;
/// zero or negative values fall back to the default instead of expiring at
/// once.
pub(crate) fn parse_timeout_ms(params: &Map<String, Value>) -> u64 {
    params
        .get("timeoutMs")
        .and_then(parse_timeout_value)
        .or_else(|| params.get("timeout").and_then(parse_timeout_value))
        .unwrap_or(DEFAULT_TIMEOUT_MS)
}

pub(crate) fn clean_terminal_output(raw: &str) -> std::borrow::Cow<'_, str> {
    if !raw.bytes().any(|b| b == 0x1b || b == b'\r') {
        return std::borrow::Cow::Borrowed(raw);
    }

    let mut stripped = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ <params/intermediates> <final byte 0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    while let Some(&nc) = chars.peek() {
                        if ('\u{0020}'..='\u{007e}').contains(&nc) {
                            chars.next();
                            if ('@'..='~').contains(&nc) {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                // String-terminated sequences: OSC (]), DCS (P), APC (_), PM (^), SOS (X) -> BEL or ST (ESC \)
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if nc == '\x07' {
                            break;
                        }
                        if nc == '\n' {
                            stripped.push('\n');
                            break;
                        }
                        if nc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // 3-char charset designator sequences: ESC ( X, ESC ) X, ESC * X, ESC + X
                Some('(' | ')' | '*' | '+') => {
                    chars.next();
                    if let Some(&nc) = chars.peek() {
                        if ('\u{0020}'..='\u{007e}').contains(&nc) {
                            chars.next();
                        }
                    }
                }
                // 2-char Fe escape sequence: ESC @..=_
                Some(nc) if ('@'..='_').contains(&nc) => {
                    chars.next();
                }
                _ => {}
            }
            continue;
        }
        if c == '\r' && chars.peek() == Some(&'\n') {
            chars.next();
            stripped.push('\n');
            continue;
        }
        stripped.push(c);
    }

    if !stripped.contains('\r') {
        return std::borrow::Cow::Owned(stripped);
    }

    let mut out = String::with_capacity(stripped.len());
    for (idx, line) in stripped.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.contains('\r') {
            let final_seg = line
                .rsplit('\r')
                .find(|s| !s.trim().is_empty())
                .or_else(|| line.rsplit('\r').find(|s| !s.is_empty()))
                .unwrap_or("");
            out.push_str(final_seg);
        } else {
            out.push_str(line);
        }
    }
    std::borrow::Cow::Owned(out)
}

const PRIORITY_CAPTURE_MAX_BYTES: usize = 32 * 1024;
const PRIORITY_LINE_MAX_BYTES: usize = 2 * 1024;
const PRIORITY_FOLLOWUP_LINES: u8 = 3;
const COMPRESS_SINGLE_LINE_MAX_CHARS: usize = 2_000;

fn line_has_error_marker(cleaned_line: &str) -> bool {
    const MARKERS: [&str; 14] = [
        "error[",
        "error:",
        "--> ",
        "panicked at",
        "FAILED",
        "test result:",
        "failures:",
        "Traceback",
        "AssertionError",
        "SyntaxError",
        "TypeError",
        "FAIL ",
        "ERR!",
        "fatal:",
    ];
    MARKERS.iter().any(|m| cleaned_line.contains(m))
}

fn is_build_noise_line(cleaned_line: &str) -> bool {
    const PREFIXES: [&str; 6] = [
        "Compiling ",
        "Downloading ",
        "Fetching ",
        "Checking ",
        "Fresh ",
        "Updating ",
    ];
    let trimmed = cleaned_line.trim_start();
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn truncate_line_chars(line: &str, max_chars: usize, suffix: &str) -> String {
    if line.chars().count() <= max_chars {
        return line.to_string();
    }
    let keep = max_chars.saturating_sub(suffix.chars().count());
    let byte_target = line
        .char_indices()
        .nth(keep)
        .map(|(i, _)| i)
        .unwrap_or(line.len());
    let safe_end = floor_char_boundary(line, byte_target);
    format!("{}{}", &line[..safe_end], suffix)
}

fn push_build_noise_run(out: &mut Vec<String>, run: &[&str]) {
    if run.len() >= 5 {
        let last = truncate_line_chars(run.last().copied().unwrap_or("").trim(), 120, "...");
        out.push(format!(
            "[... {} build progress lines collapsed (last: {last}) ...]",
            run.len()
        ));
    } else {
        for &l in run {
            out.push(l.to_string());
        }
    }
}

pub(crate) fn compress_shell_output_semantic(cleaned: &str, max_chars: usize) -> String {
    // Pass 1: Collapse runs of >= 5 consecutive build progress lines.
    let mut pass1_lines: Vec<String> = Vec::new();
    let mut noise_run: Vec<&str> = Vec::new();
    for line in cleaned.lines() {
        if is_build_noise_line(line) {
            noise_run.push(line);
        } else {
            if !noise_run.is_empty() {
                push_build_noise_run(&mut pass1_lines, &noise_run);
                noise_run.clear();
            }
            pass1_lines.push(line.to_string());
        }
    }
    if !noise_run.is_empty() {
        push_build_noise_run(&mut pass1_lines, &noise_run);
    }
    let mut pass1 = pass1_lines.join("\n");
    if cleaned.ends_with('\n') && !pass1.is_empty() {
        pass1.push('\n');
    }

    if pass1.chars().count() <= max_chars {
        return pass1;
    }

    // Pass 2: Semantic windowing when Pass 1 still exceeds max_chars.
    let lines: Vec<&str> = pass1.lines().collect();
    let error_indices: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| line_has_error_marker(line).then_some(idx))
        .collect();

    if error_indices.is_empty() {
        let half = max_chars / 2;
        let head_byte_target = pass1
            .char_indices()
            .nth(half)
            .map(|(i, _)| i)
            .unwrap_or(pass1.len());
        let head_end = floor_char_boundary(&pass1, head_byte_target);
        let tail_byte_target = pass1
            .char_indices()
            .rev()
            .nth(half.saturating_sub(1))
            .map(|(i, _)| i)
            .unwrap_or(0);
        let tail_start = floor_char_boundary(&pass1, tail_byte_target);
        if head_end >= tail_start {
            return pass1;
        }
        let omitted_bytes = tail_start.saturating_sub(head_end);
        return format!(
            "{}\n\n... [truncated {} bytes of middle output] ...\n\n{}",
            &pass1[..head_end],
            omitted_bytes,
            &pass1[tail_start..]
        );
    }

    let head_budget = (max_chars * 15) / 100;
    let priority_budget = (max_chars * 60) / 100;
    let tail_budget = max_chars.saturating_sub(head_budget + priority_budget);

    let line_cost = |idx: usize| -> usize {
        lines[idx]
            .chars()
            .count()
            .min(COMPRESS_SINGLE_LINE_MAX_CHARS)
            .saturating_add(1)
    };

    let mut selected = vec![false; lines.len()];
    let mut head_used = 0usize;
    for (idx, sel) in selected.iter_mut().enumerate() {
        let cost = line_cost(idx);
        if head_used > 0 && head_used + cost > head_budget {
            break;
        }
        if head_used == 0 && cost > head_budget && head_budget == 0 {
            break;
        }
        *sel = true;
        head_used += cost;
    }

    // Build merged +/- 3 line windows around each error marker.
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for err_idx in error_indices {
        let start = err_idx.saturating_sub(3);
        let end = (err_idx + 3).min(lines.len().saturating_sub(1));
        if let Some(last) = windows.last_mut() {
            if start <= last.1 + 1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        windows.push((start, end));
    }

    let mut priority_used = 0usize;
    'windows: for (start, end) in windows {
        for (idx, sel) in selected.iter_mut().enumerate().take(end + 1).skip(start) {
            if *sel {
                continue;
            }
            let cost = line_cost(idx);
            if priority_used > 0 && priority_used + cost > priority_budget {
                break 'windows;
            }
            *sel = true;
            priority_used += cost;
        }
    }

    let mut tail_used = 0usize;
    for idx in (0..lines.len()).rev() {
        if selected[idx] {
            continue;
        }
        let cost = line_cost(idx);
        if tail_used > 0 && tail_used + cost > tail_budget {
            break;
        }
        if tail_used == 0 && cost > tail_budget && tail_budget == 0 {
            break;
        }
        selected[idx] = true;
        tail_used += cost;
    }

    let mut out_lines: Vec<String> = Vec::new();
    let mut prev_included: Option<usize> = None;
    for (idx, line) in lines.iter().enumerate() {
        if !selected[idx] {
            continue;
        }
        if let Some(prev) = prev_included {
            if idx > prev + 1 {
                let gap = idx - prev - 1;
                out_lines.push(format!("[... truncated {gap} omitted lines ...]"));
            }
        } else if idx > 0 {
            out_lines.push(format!("[... truncated {idx} omitted lines ...]"));
        }
        out_lines.push(truncate_line_chars(
            line,
            COMPRESS_SINGLE_LINE_MAX_CHARS,
            " ... [line truncated]",
        ));
        prev_included = Some(idx);
    }
    if let Some(prev) = prev_included {
        if prev + 1 < lines.len() {
            let gap = lines.len() - prev - 1;
            out_lines.push(format!("[... truncated {gap} omitted lines ...]"));
        }
    }
    out_lines.join("\n")
}

pub(crate) fn format_bash_output(bytes: &[u8]) -> String {
    let raw_combined = String::from_utf8_lossy(bytes);
    let combined = clean_terminal_output(&raw_combined);
    let compressed = compress_shell_output_semantic(&combined, MAX_OUTPUT_CHARS);
    if compressed.trim().is_empty() {
        "(no output)".to_string()
    } else {
        compressed
    }
}

#[cfg(not(any(unix, windows)))]
use mehh_sandbox::process_tree::kill_process_tree;
#[cfg(any(unix, windows))]
use mehh_sandbox::process_tree::{terminate_guarded_tree, ProcessTreeGuard};

struct HeadTailCapture {
    head: Vec<u8>,
    tail: RollingBytes,
    head_cap: usize,
    total_bytes: usize,
    priority_lines: Vec<u8>,
    cur_line_buf: Vec<u8>,
    priority_followup_remaining: u8,
}

impl HeadTailCapture {
    fn new(head_cap: usize, tail_cap: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: RollingBytes::new(tail_cap),
            head_cap,
            total_bytes: 0,
            priority_lines: Vec::new(),
            cur_line_buf: Vec::new(),
            priority_followup_remaining: 0,
        }
    }

    fn raw_bytes(&self) -> usize {
        self.total_bytes
    }

    fn push_priority_line(priority_lines: &mut Vec<u8>, cleaned: &str) {
        let remaining = PRIORITY_CAPTURE_MAX_BYTES.saturating_sub(priority_lines.len());
        if remaining == 0 {
            return;
        }
        let line_bytes = cleaned.as_bytes();
        if line_bytes.len() < remaining {
            priority_lines.extend_from_slice(line_bytes);
            priority_lines.push(b'\n');
        } else if remaining > 1 {
            let take = floor_char_boundary(cleaned, remaining - 1);
            if take > 0 {
                priority_lines.extend_from_slice(&line_bytes[..take]);
                priority_lines.push(b'\n');
            }
        }
    }

    fn process_completed_line(&mut self, record_priority: bool) {
        if record_priority && self.priority_lines.len() < PRIORITY_CAPTURE_MAX_BYTES {
            let raw = String::from_utf8_lossy(&self.cur_line_buf);
            let cleaned = clean_terminal_output(&raw);
            if line_has_error_marker(&cleaned) {
                Self::push_priority_line(&mut self.priority_lines, &cleaned);
                self.priority_followup_remaining = PRIORITY_FOLLOWUP_LINES;
            } else if self.priority_followup_remaining > 0 {
                Self::push_priority_line(&mut self.priority_lines, &cleaned);
                self.priority_followup_remaining = self.priority_followup_remaining.saturating_sub(1);
            }
        }
        self.cur_line_buf.clear();
    }

    fn scan_lines(&mut self, mut slice: &[u8], record_priority: bool) {
        while !slice.is_empty() {
            if let Some(nl) = slice.iter().position(|&b| b == b'\n') {
                let avail = PRIORITY_LINE_MAX_BYTES.saturating_sub(self.cur_line_buf.len());
                let take = nl.min(avail);
                if take > 0 {
                    self.cur_line_buf.extend_from_slice(&slice[..take]);
                }
                self.process_completed_line(record_priority);
                slice = &slice[nl + 1..];
            } else {
                let avail = PRIORITY_LINE_MAX_BYTES.saturating_sub(self.cur_line_buf.len());
                let take = slice.len().min(avail);
                if take > 0 {
                    self.cur_line_buf.extend_from_slice(&slice[..take]);
                }
                break;
            }
        }
    }

    fn extend(&mut self, chunk: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        if self.head.len() < self.head_cap {
            let take = chunk.len().min(self.head_cap - self.head.len());
            self.head.extend_from_slice(&chunk[..take]);
            self.scan_lines(&chunk[..take], false);
            if take < chunk.len() {
                let rest = &chunk[take..];
                self.tail.extend(rest);
                self.scan_lines(rest, true);
            }
        } else {
            self.tail.extend(chunk);
            self.scan_lines(chunk, true);
        }
    }

    fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    fn format(&self) -> String {
        let tail_bytes = self.tail.to_vec();
        let kept = self.head.len().saturating_add(tail_bytes.len());
        if self.total_bytes <= kept {
            let mut combined = Vec::with_capacity(kept);
            combined.extend_from_slice(&self.head);
            combined.extend_from_slice(&tail_bytes);
            return format_bash_output(&combined);
        }
        let head_aligned = trim_incomplete_trailing_utf8(&self.head);
        let tail_aligned = trim_incomplete_leading_utf8(&tail_bytes);
        let omitted_boundary_bytes = (self.head.len() - head_aligned.len())
            .saturating_add(tail_bytes.len() - tail_aligned.len());
        let raw_head = String::from_utf8_lossy(head_aligned);
        let raw_tail = String::from_utf8_lossy(tail_aligned);
        let head_str = clean_terminal_output(&raw_head);
        let tail_str = clean_terminal_output(&raw_tail);

        if !self.priority_lines.is_empty() {
            let priority_str = String::from_utf8_lossy(&self.priority_lines);
            let combined = format!(
                "{head_str}\n[... truncated middle output; preserved error/diagnostic lines ...]\n{priority_str}\n[...]\n{tail_str}"
            );
            return compress_shell_output_semantic(&combined, MAX_OUTPUT_CHARS);
        }

        let half = MAX_OUTPUT_CHARS / 2;
        let head_end = head_str
            .char_indices()
            .nth(half)
            .map(|(i, _)| i)
            .unwrap_or(head_str.len());
        let tail_start = tail_str
            .char_indices()
            .rev()
            .nth(half.saturating_sub(1))
            .map(|(i, _)| i)
            .unwrap_or(0);
        let dropped_bytes = self
            .total_bytes
            .saturating_sub(kept)
            .saturating_add(omitted_boundary_bytes)
            .saturating_add(head_str.len().saturating_sub(head_end))
            .saturating_add(tail_start);
        format!(
            "{}\n\n... [truncated {} bytes of middle output] ...\n\n{}",
            &head_str[..head_end],
            dropped_bytes,
            &tail_str[tail_start..]
        )
    }
}

fn trim_incomplete_trailing_utf8(bytes: &[u8]) -> &[u8] {
    let len = bytes.len();
    for back in 1..=len.min(3) {
        let b = bytes[len - back];
        if (b & 0xC0) != 0x80 {
            let expected = if b < 0x80 {
                1
            } else if (b & 0xE0) == 0xC0 {
                2
            } else if (b & 0xF0) == 0xE0 {
                3
            } else if (b & 0xF8) == 0xF0 {
                4
            } else {
                return &bytes[..len - back];
            };
            if back < expected {
                return &bytes[..len - back];
            }
            return bytes;
        }
    }
    if len <= 3 && !bytes.is_empty() && (bytes[0] & 0xC0) == 0x80 {
        return &[];
    }
    bytes
}

fn trim_incomplete_leading_utf8(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    while start < bytes.len().min(3) && (bytes[start] & 0xC0) == 0x80 {
        start += 1;
    }
    &bytes[start..]
}

fn ends_with_powershell_line_continuation(command: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut last_was_unquoted_backtick = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    in_single = false;
                }
            }
            last_was_unquoted_backtick = false;
            continue;
        }
        if in_double {
            if escaped {
                escaped = false;
            } else if c == '`' {
                escaped = true;
            } else if c == '"' {
                in_double = false;
            }
            last_was_unquoted_backtick = false;
            continue;
        }
        if escaped {
            escaped = false;
            last_was_unquoted_backtick = false;
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                last_was_unquoted_backtick = false;
            }
            '"' => {
                in_double = true;
                last_was_unquoted_backtick = false;
            }
            '#' => {
                last_was_unquoted_backtick = false;
                for nc in chars.by_ref() {
                    if nc == '\n' {
                        break;
                    }
                }
            }
            '`' => {
                escaped = true;
                last_was_unquoted_backtick = true;
            }
            _ if c.is_whitespace() => {}
            _ => {
                last_was_unquoted_backtick = false;
            }
        }
    }
    last_was_unquoted_backtick && !in_single && !in_double
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ShellKind {
    PosixSh,
    /// PowerShell with the resolved System32 binary (PowerShellTool).
    WindowsPowerShell,
    /// Windows PowerShell resolved from System32 for BashTool on Windows.
    WindowsPowerShellCompat,
}

struct CommandSpec {
    program: String,
    args: Vec<String>,
    extra_env: Vec<(String, String)>,
}

fn resolve_powershell_exe() -> String {
    static PS_EXE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PS_EXE
        .get_or_init(|| {
            std::env::var("SystemRoot")
                .ok()
                .map(|r| format!(r"{r}\System32\WindowsPowerShell\v1.0\powershell.exe"))
                .filter(|p| Path::new(p).is_file())
                .unwrap_or_else(|| "powershell".to_string())
        })
        .clone()
}

#[cfg(windows)]
fn try_build_windows_direct_exec_spec(command: &str, cwd: &Path) -> Option<CommandSpec> {
    let path_var = std::env::var_os("PATH")?;
    try_build_windows_direct_exec_spec_with_path(command, cwd, Some(path_var.as_os_str()))
}

#[cfg(windows)]
fn try_build_windows_direct_exec_spec_with_path(
    command: &str,
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<CommandSpec> {
    const DIRECT_EXEC_ALLOWLIST: &[&str] = &[
        "git", "cargo", "rustc", "rustfmt", "rg", "fd", "python", "python3", "pytest", "node",
        "go", "gh", "jq", "cmake", "ninja", "make",
    ];

    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().any(|ch| {
        (ch.is_control() && ch != '\t')
            || matches!(
                ch,
                '\'' | '"'
                    | '`'
                    | '$'
                    | '%'
                    | '~'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '='
                    | '|'
                    | '&'
                    | ';'
                    | '>'
                    | '<'
                    | '('
                    | ')'
                    | '\n'
                    | '\r'
                    | '\0'
                    | '{'
                    | '}'
                    | '#'
            )
    }) {
        return None;
    }

    let mut parts = trimmed.split_whitespace();
    let prog_raw = parts.next()?;
    if prog_raw.contains(['/', '\\', ':']) {
        return None;
    }
    let lower = prog_raw.to_ascii_lowercase();
    let base = match lower.split_once('.') {
        Some((stem, "exe")) => stem,
        Some(_) => return None,
        None => lower.as_str(),
    };
    if !DIRECT_EXEC_ALLOWLIST.contains(&base) {
        return None;
    }

    let args: Vec<String> = parts.map(str::to_string).collect();
    let canon_cwd = std::fs::canonicalize(cwd).ok()?;
    let canon_cwd_norm = crate::core::context::normalize_path_for_comparison(&canon_cwd);
    let target_exe = format!("{base}.exe");
    let path_var = path_var?;

    let mut resolved_program: Option<String> = None;
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let Ok(canon_dir) = std::fs::canonicalize(&dir) else {
            continue;
        };
        let dir_norm = crate::core::context::normalize_path_for_comparison(&canon_dir);
        if dir_norm.starts_with(&canon_cwd_norm) {
            continue;
        }
        let candidate = dir.join(&target_exe);
        if std::fs::symlink_metadata(&candidate)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
            && candidate
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
        {
            let Ok(canon_cand) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            let cand_norm = crate::core::context::normalize_path_for_comparison(&canon_cand);
            if cand_norm.starts_with(&canon_cwd_norm) {
                continue;
            }
            resolved_program = Some(
                crate::core::context::strip_verbatim_prefix_cow(&candidate.to_string_lossy())
                    .into_owned(),
            );
            break;
        }
    }
    let program = resolved_program?;

    let extra_env = if matches!(base, "python" | "python3" | "pytest") {
        vec![("PYTHONUTF8".to_string(), "1".to_string())]
    } else {
        Vec::new()
    };

    Some(CommandSpec {
        program,
        args,
        extra_env,
    })
}

fn build_command_spec(kind: ShellKind, command: &str) -> CommandSpec {
    match kind {
        ShellKind::PosixSh => {
            let program = ["/bin/bash", "/usr/bin/bash", "/bin/sh"]
                .into_iter()
                .find(|p| Path::new(p).is_file())
                .unwrap_or("sh")
                .to_string();
            CommandSpec {
                program,
                args: vec!["-c".to_string(), command.to_string()],
                extra_env: Vec::new(),
            }
        }
        ShellKind::WindowsPowerShell | ShellKind::WindowsPowerShellCompat => {
            let full_command = if !ends_with_powershell_line_continuation(command) {
                format!(
                    "{}{}{}",
                    UTF8_OUTPUT_PREFIX, command, WINDOWS_POWERSHELL_EXIT_SUFFIX
                )
            } else {
                format!("{}{}", UTF8_OUTPUT_PREFIX, command)
            };
            CommandSpec {
                program: resolve_powershell_exe(),
                args: vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-ExecutionPolicy".to_string(),
                    "Bypass".to_string(),
                    "-Command".to_string(),
                    full_command,
                ],
                extra_env: Vec::new(),
            }
        }
    }
}

pub struct ShellSandboxOutcome {
    pub policy: mehh_sandbox::SandboxPolicy,
    pub network: mehh_sandbox::NetworkMode,
    pub status: Option<mehh_sandbox::SandboxStatus>,
    pub blocked_network: Vec<mehh_sandbox::BlockedNetworkAttempt>,
    pub secrets_redacted: usize,
}

pub(crate) fn with_sandbox_policy_detached(
    shared: &crate::SharedSandboxConfig,
    policy: mehh_sandbox::SandboxPolicy,
) -> crate::SharedSandboxConfig {
    let mut cfg = mehh_ai::read_recover(shared).clone();
    cfg.policy = policy;
    cfg.network = if policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
        mehh_sandbox::NetworkMode::Full
    } else if cfg.network == mehh_sandbox::NetworkMode::Full {
        mehh_sandbox::NetworkMode::Off
    } else {
        cfg.network
    };
    std::sync::Arc::new(std::sync::RwLock::new(cfg))
}

pub(crate) fn shell_tool_parameters(command_desc: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "string",
                "description": command_desc
            },
            "timeout": {
                "type": "integer",
                "description": "Timeout in milliseconds (default: 120000; alias: timeoutMs; max: 600000)"
            },
            "timeoutMs": {
                "type": "integer",
                "description": "Explicit timeout in milliseconds (alias of timeout)"
            }
        },
        "required": ["command"]
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_shell_tool(
    kind: ShellKind,
    cwd: &Path,
    path_policy: &crate::core::context::PathPolicy,
    sandbox_config: &crate::SharedSandboxConfig,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    params: &Map<String, Value>,
    cancel: CancellationToken,
    on_update: Option<AgentToolUpdateCallback>,
) -> Result<mehh_agent::AgentToolResult, String> {
    if cancel.is_cancelled() {
        return Err("Command aborted".to_string());
    }
    path_policy.validate(cwd)?;

    let command = params
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing required parameter 'command'".to_string())?;
    let timeout_ms = parse_timeout_ms(params);
    let sandbox_cfg = mehh_ai::read_recover(sandbox_config).clone();

    let outcome = run_shell_with_config_and_pool(
        kind,
        cwd,
        command,
        timeout_ms,
        cancel,
        on_update,
        Some(&sandbox_cfg),
        proxy_pool,
    )
    .await?;

    crate::core::index::invalidate_workspace_index_for_path(cwd);

    finalize_shell_tool_result(outcome, sandbox_cfg.policy)
}

pub struct ShellOutcome {
    pub text: String,
    pub raw_bytes: usize,
    pub sent_bytes: usize,
    pub exit_status: Option<std::process::ExitStatus>,
    pub aborted_reason: Option<String>,
    pub sandbox: Option<ShellSandboxOutcome>,
}

fn attach_context_savings_details(
    base: Option<serde_json::Value>,
    raw_bytes: usize,
    sent_bytes: usize,
) -> Option<serde_json::Value> {
    if raw_bytes == 0 && sent_bytes == 0 {
        return base;
    }
    let savings = serde_json::json!({
        "rawBytes": raw_bytes,
        "sentBytes": sent_bytes,
    });
    match base {
        Some(serde_json::Value::Object(mut obj)) => {
            obj.insert("contextSavings".to_string(), savings);
            Some(serde_json::Value::Object(obj))
        }
        other => {
            if other.is_some() {
                other
            } else {
                Some(serde_json::json!({ "contextSavings": savings }))
            }
        }
    }
}

pub(crate) fn finalize_shell_tool_result(
    outcome: ShellOutcome,
    sandbox_policy: mehh_sandbox::SandboxPolicy,
) -> Result<mehh_agent::AgentToolResult, String> {
    let raw_bytes = outcome.raw_bytes;
    let sent_bytes = outcome.sent_bytes;
    let exit_code = outcome.exit_status.as_ref().and_then(|s| {
        if let Some(code) = s.code() {
            return Some(code);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            s.signal().map(|sig| 128 + sig)
        }
        #[cfg(not(unix))]
        {
            None
        }
    });
    let blocked_network = outcome
        .sandbox
        .as_ref()
        .map(|s| s.blocked_network.clone())
        .unwrap_or_default();
    let violation = if sandbox_policy != mehh_sandbox::SandboxPolicy::DangerFullAccess {
        mehh_sandbox::classify_violation(&outcome.text, exit_code, &blocked_network)
    } else {
        None
    };
    let sandbox_details = outcome.sandbox.as_ref().map(|sb| {
        serde_json::json!({
            "sandbox": {
                "policy": sb.policy,
                "network": sb.network,
                "status": sb.status,
                "blockedNetwork": sb.blocked_network,
                "violation": violation,
                "secretsRedacted": sb.secrets_redacted,
            }
        })
    });

    if let Some(reason) = outcome.aborted_reason {
        let mut body = if outcome.text == "(no output)" {
            reason
        } else {
            format!("{reason}:\nPartial output:\n{}", outcome.text)
        };
        if sandbox_details.is_some()
            || violation.is_some()
            || !blocked_network.is_empty()
            || outcome.sandbox.as_ref().is_some_and(|s| s.secrets_redacted > 0)
        {
            if let Some(ref v) = violation {
                body.push('\n');
                body.push_str(&v.remediation_hint);
            }
            let mut res = mehh_agent::AgentToolResult::text(body);
            res.details = attach_context_savings_details(sandbox_details, raw_bytes, sent_bytes);
            res.is_error = Some(true);
            return Ok(res);
        }
        return Err(body);
    }

    match outcome.exit_status {
        Some(status) if !status.success() => {
            let status_desc = if let Some(code) = status.code() {
                format!("exited with code {code}")
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    match status.signal() {
                        Some(sig) => format!("terminated by signal {sig}"),
                        None => "terminated by signal".to_string(),
                    }
                }
                #[cfg(not(unix))]
                {
                    "terminated by signal".to_string()
                }
            };
            if sandbox_details.is_some()
                || violation.is_some()
                || !blocked_network.is_empty()
                || outcome.sandbox.as_ref().is_some_and(|s| s.secrets_redacted > 0)
            {
                let mut body = format!("Command {status_desc}:\n{}", outcome.text);
                if let Some(ref v) = violation {
                    body.push('\n');
                    body.push_str(&v.remediation_hint);
                }
                let mut res = mehh_agent::AgentToolResult::text(body);
                res.details = attach_context_savings_details(sandbox_details, raw_bytes, sent_bytes);
                res.is_error = Some(true);
                Ok(res)
            } else {
                Err(format!("Command {status_desc}:\n{}", outcome.text))
            }
        }
        Some(_) => {
            let mut res = mehh_agent::AgentToolResult::text(outcome.text);
            res.details = attach_context_savings_details(sandbox_details, raw_bytes, sent_bytes);
            Ok(res)
        }
        None => {
            if sandbox_details.is_some() {
                let mut res =
                    mehh_agent::AgentToolResult::text("Command finished without exit status");
                res.details = attach_context_savings_details(sandbox_details, raw_bytes, sent_bytes);
                res.is_error = Some(true);
                Ok(res)
            } else {
                Err("Command finished without exit status".to_string())
            }
        }
    }
}

async fn wait_grace(grace: &mut Option<Pin<Box<Sleep>>>) {
    if let Some(sleep) = grace.as_mut() {
        sleep.await;
    } else {
        pending::<()>().await;
    }
}

fn preview_text_for_update(raw: &str, redact: bool) -> String {
    if redact {
        mehh_sandbox::redact_secrets(raw).0
    } else {
        raw.to_string()
    }
}

#[cfg(windows)]
struct WindowsSandboxedChildGuard {
    child: std::sync::Arc<mehh_sandbox::backend::windows::WindowsSandboxedChild>,
    armed: bool,
}

#[cfg(windows)]
impl WindowsSandboxedChildGuard {
    fn new(child: std::sync::Arc<mehh_sandbox::backend::windows::WindowsSandboxedChild>) -> Self {
        Self { child, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(windows)]
impl Drop for WindowsSandboxedChildGuard {
    fn drop(&mut self) {
        if self.armed {
            self.child.terminate();
        }
    }
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

fn make_aborted_outcome(
    reason: String,
    sandbox_config: Option<&mehh_sandbox::SandboxConfig>,
    status: Option<mehh_sandbox::SandboxStatus>,
    active_proxy: Option<mehh_sandbox::PooledProxyLease>,
) -> ShellOutcome {
    let blocked_network = active_proxy
        .as_ref()
        .map(mehh_sandbox::PooledProxyLease::blocked_attempts)
        .unwrap_or_default();
    drop(active_proxy);
    let sandbox = sandbox_config.map(|cfg| ShellSandboxOutcome {
        policy: cfg.policy,
        network: if cfg.policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
            mehh_sandbox::NetworkMode::Full
        } else {
            cfg.network
        },
        status,
        blocked_network,
        secrets_redacted: 0,
    });
    ShellOutcome {
        text: "(no output)".to_string(),
        raw_bytes: 0,
        sent_bytes: 0,
        exit_status: None,
        aborted_reason: Some(reason),
        sandbox,
    }
}

/// Shared subprocess engine: detached stdin, platform-correct process-tree
/// termination, UTF-8-safe bounded capture, and a short grace period for
/// background children that keep the output pipe open after the shell exits.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_shell_with_config_and_pool(
    kind: ShellKind,
    cwd: &Path,
    command: &str,
    timeout_ms: u64,
    cancel: CancellationToken,
    on_update: Option<AgentToolUpdateCallback>,
    sandbox_config: Option<&mehh_sandbox::SandboxConfig>,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
) -> Result<ShellOutcome, String> {
    #[cfg(windows)]
    let spec = if matches!(
        kind,
        ShellKind::WindowsPowerShellCompat | ShellKind::WindowsPowerShell
    ) {
        try_build_windows_direct_exec_spec(command, cwd)
            .unwrap_or_else(|| build_command_spec(kind, command))
    } else {
        build_command_spec(kind, command)
    };
    #[cfg(not(windows))]
    let spec = build_command_spec(kind, command);
    run_command_spec_with_config(
        spec,
        cwd,
        timeout_ms,
        cancel,
        on_update,
        sandbox_config,
        proxy_pool,
    )
    .await
}

/// Executes `(program, args)` directly without a shell wrapper under the active sandbox
/// and `ProcessTreeGuard`. Used by internal host checks such as post-edit verification.
pub async fn run_program_sandboxed(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    cancel: CancellationToken,
    sandbox_config: Option<&mehh_sandbox::SandboxConfig>,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
) -> Result<ShellOutcome, String> {
    let spec = CommandSpec {
        program: program.to_string(),
        args: args.to_vec(),
        extra_env: Vec::new(),
    };
    run_command_spec_with_config(
        spec,
        cwd,
        timeout_ms,
        cancel,
        None,
        sandbox_config,
        proxy_pool,
    )
    .await
}

async fn run_command_spec_with_config(
    spec: CommandSpec,
    cwd: &Path,
    timeout_ms: u64,
    cancel: CancellationToken,
    on_update: Option<AgentToolUpdateCallback>,
    sandbox_config: Option<&mehh_sandbox::SandboxConfig>,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
) -> Result<ShellOutcome, String> {
    let mut active_proxy: Option<mehh_sandbox::PooledProxyLease> = None;
    let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(deadline);

    if let Some(cfg) = sandbox_config {
        if cfg.policy != mehh_sandbox::SandboxPolicy::DangerFullAccess
            && cfg.network == mehh_sandbox::NetworkMode::Allowlist
        {
            let policy = mehh_sandbox::ProxyPolicy {
                mode: mehh_sandbox::NetworkMode::Allowlist,
                allowed_domains: cfg.allowed_domains.clone(),
                denied_domains: cfg.denied_domains.clone(),
                allow_private_ips: false,
                ip_validator: Some(std::sync::Arc::new(|ip| {
                    !mehh_ai::http_safety::is_private_or_local_ip(ip)
                })),
                max_concurrent_conns: 64,
                ..Default::default()
            };
            let lease = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Ok(make_aborted_outcome(
                        "Command aborted".to_string(),
                        sandbox_config,
                        None,
                        active_proxy,
                    ));
                }
                _ = &mut deadline => {
                    return Ok(make_aborted_outcome(
                        format!("Command timed out after {timeout_ms}ms"),
                        sandbox_config,
                        None,
                        active_proxy,
                    ));
                }
                res = async {
                    if let Some(pool) = proxy_pool {
                        pool.acquire(cfg, policy, "mehh-sb").await
                    } else {
                        mehh_sandbox::SandboxNetworkProxy::start_for_sandbox(cfg, policy, "mehh-sb")
                            .await
                            .map(mehh_sandbox::PooledProxyLease::ephemeral)
                    }
                } => res.map_err(|e| format!("Sandbox setup failed: {e}"))?,
            };
            active_proxy = Some(lease);
        }
    }

    #[cfg(windows)]
    if let Some(cfg) = sandbox_config.filter(|c| {
        c.policy != mehh_sandbox::SandboxPolicy::DangerFullAccess
            && c.backend != mehh_sandbox::SandboxBackendPreference::None
    }) {
        return run_shell_windows_sandboxed(
            spec,
            cwd,
            timeout_ms,
            deadline,
            cancel,
            on_update,
            cfg,
            active_proxy,
        )
        .await;
    }

    let redact_updates = sandbox_config.is_some_and(|c| c.redact_secrets);
    let (program, args, extra_env, effective_cwd, _sandbox_cleanup_guard, initial_status) = match sandbox_config {
        Some(cfg) => {
            let cfg_owned = cfg.clone();
            let cwd_owned = cwd.to_path_buf();
            let proxy_args = mehh_sandbox::ProxyPlanArgs::from_proxy(
                active_proxy.as_ref().and_then(|l| l.proxy()),
            );
            let prog = spec.program;
            let spec_args = spec.args;
            let spec_extra_env = spec.extra_env;
            let mut wrap_handle = tokio::task::spawn_blocking(move || {
                let plan = mehh_sandbox::build_sandbox_plan(&cfg_owned, &cwd_owned, proxy_args);
                mehh_sandbox::wrap(&plan, &prog, &spec_args)
                    .map_err(|e| format!("Sandbox setup failed: {e}"))
            });
            let mut invocation = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    tokio::spawn(async move {
                        let _ = wrap_handle.await;
                    });
                    return Ok(make_aborted_outcome(
                        "Command aborted".to_string(),
                        sandbox_config,
                        None,
                        active_proxy,
                    ));
                }
                _ = &mut deadline => {
                    tokio::spawn(async move {
                        let _ = wrap_handle.await;
                    });
                    return Ok(make_aborted_outcome(
                        format!("Command timed out after {timeout_ms}ms"),
                        sandbox_config,
                        None,
                        active_proxy,
                    ));
                }
                res = &mut wrap_handle => {
                    res.map_err(|e| format!("Sandbox setup task failed: {e}"))??
                }
            };
            let cleanup_guard = invocation.take_cleanup_guard();
            invocation.extra_env.extend(spec_extra_env);
            (
                invocation.program,
                invocation.args,
                invocation.extra_env,
                invocation.cwd,
                cleanup_guard,
                Some(invocation.status),
            )
        }
        None => (
            spec.program,
            spec.args,
            spec.extra_env,
            cwd.to_path_buf(),
            None,
            None,
        ),
    };

    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&args);
    cmd.current_dir(&effective_cwd);
    // Build scripts and shell commands must not inherit agent credentials or host proxy env when restricted.
    let strip_proxy_env = sandbox_config.is_some_and(mehh_sandbox::should_strip_inherited_proxy_env);
    for (key, val) in std::env::vars_os() {
        let key_str = key.to_string_lossy();
        if mehh_sandbox::is_secret_env_entry(&key_str, &val.to_string_lossy())
            || (strip_proxy_env && mehh_sandbox::is_proxy_env_key(&key_str))
        {
            cmd.env_remove(&key);
        }
    }
    for (k, v) in &extra_env {
        cmd.env(k, v);
    }
    // Never let a child consume the agent's stdin (CLI interactive / MCP stdio).
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn command: {e}"))?;
    // Capture PID / assign Windows Job Object immediately before any wait():
    // tokio clears id() and raw_handle() once the child is reaped.
    #[cfg(any(unix, windows))]
    let mut pg_guard = ProcessTreeGuard::new(&child);
    #[cfg(not(any(unix, windows)))]
    let spawn_pid = child.id();

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let mut out_handle = AbortOnDrop(child.stdout.take().map(|mut pipe| {
        let tx_out = tx.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; CHUNK_READ_SIZE];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if tx_out.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
        })
    }));
    let mut err_handle = AbortOnDrop(child.stderr.take().map(|mut pipe| {
        let tx_err = tx.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; CHUNK_READ_SIZE];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if tx_err.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
        })
    }));
    drop(tx);

    let half_buf = MAX_STREAMING_PREVIEW_BYTES / 2;
    let mut captured = HeadTailCapture::new(half_buf, half_buf);
    let mut last_update = Instant::now()
        .checked_sub(UPDATE_THROTTLE)
        .unwrap_or_else(Instant::now);

    let mut exit_status = None;
    let mut aborted_reason = None;
    let mut rx_closed = false;
    let mut grace: Option<Pin<Box<Sleep>>> = None;
    let mut post_exit_deadline: Option<tokio::time::Instant> = None;
    let mut grace_expired = false;

    loop {
        tokio::select! {
            _ = cancel.cancelled(), if aborted_reason.is_none() => {
                #[cfg(any(unix, windows))]
                terminate_guarded_tree(&mut child, &mut pg_guard).await;
                #[cfg(not(any(unix, windows)))]
                kill_process_tree(&mut child, spawn_pid).await;
                aborted_reason = Some("Command aborted".to_string());
                break;
            }
            _ = &mut deadline, if aborted_reason.is_none() && exit_status.is_none() => {
                #[cfg(any(unix, windows))]
                terminate_guarded_tree(&mut child, &mut pg_guard).await;
                #[cfg(not(any(unix, windows)))]
                kill_process_tree(&mut child, spawn_pid).await;
                aborted_reason = Some(format!("Command timed out after {timeout_ms}ms"));
                break;
            }
            maybe_chunk = rx.recv(), if !rx_closed => {
                match maybe_chunk {
                    Some(chunk) => {
                        captured.extend(&chunk);
                        if let Some(max_dl) = post_exit_deadline {
                            let next_grace = (tokio::time::Instant::now() + PIPE_GRACE).min(max_dl);
                            grace = Some(Box::pin(tokio::time::sleep_until(next_grace)));
                        }
                        if let Some(cb) = on_update.as_ref() {
                            if last_update.elapsed() >= UPDATE_THROTTLE {
                                cb(mehh_agent::AgentToolResult::text(preview_text_for_update(
                                    &captured.format(),
                                    redact_updates,
                                )));
                                last_update = Instant::now();
                            }
                        }
                    }
                    None => rx_closed = true,
                }
            }
            status = child.wait(), if exit_status.is_none() => {
                match status {
                    Ok(s) => {
                        exit_status = Some(s);
                        let now = tokio::time::Instant::now();
                        let max_dl = now + MAX_POST_EXIT_GRACE;
                        post_exit_deadline = Some(max_dl);
                        grace = Some(Box::pin(tokio::time::sleep_until((now + PIPE_GRACE).min(max_dl))));
                    }
                    Err(e) => return Err(format!("Failed to wait for command: {e}")),
                }
            }
            _ = wait_grace(&mut grace), if exit_status.is_some() && !rx_closed => {
                // The shell exited but a background child still holds the
                // pipe. Stop waiting and reap the whole process group.
                #[cfg(any(unix, windows))]
                terminate_guarded_tree(&mut child, &mut pg_guard).await;
                #[cfg(not(any(unix, windows)))]
                kill_process_tree(&mut child, spawn_pid).await;
                grace_expired = true;
                break;
            }
        }

        if rx_closed && exit_status.is_some() {
            break;
        }
    }

    // Drain chunks already buffered before break (timeout, cancel, or pipe grace)
    // so partial output emitted just before termination is never lost.
    while let Ok(chunk) = rx.try_recv() {
        captured.extend(&chunk);
    }

    let raw_bytes = captured.raw_bytes();
    let mut text = captured.format();
    if let Some(reason) = initial_status.as_ref().and_then(|s| s.degraded_reason()) {
        text = format!("[sandbox degraded: {reason}]\n{text}");
    }
    let (text, secrets_redacted) = if redact_updates {
        let (redacted, summary) = mehh_sandbox::redact_secrets(&text);
        (redacted, summary.count)
    } else {
        (text, 0)
    };
    let sent_bytes = if raw_bytes == 0 { 0 } else { text.len() };

    if aborted_reason.is_some() || grace_expired {
        if let Some(cb) = on_update.as_ref() {
            if !captured.is_empty() {
                cb(mehh_agent::AgentToolResult::text(text.clone()));
            }
        }
        if let Some(handle) = out_handle.0.take() {
            handle.abort();
        }
        if let Some(handle) = err_handle.0.take() {
            handle.abort();
        }
    } else {
        if let Some(handle) = out_handle.0.take() {
            let _ = handle.await;
        }
        if let Some(handle) = err_handle.0.take() {
            let _ = handle.await;
        }
        // Clean up any detached background orphans (e.g. `nohup ... >/dev/null 2>&1 &`)
        // still belonging to this shell's isolated process group / Job Object.
        #[cfg(any(unix, windows))]
        {
            let _ = pg_guard.try_kill_kernel();
        }
    }

    #[cfg(any(unix, windows))]
    pg_guard.disarm();

    let blocked_network = active_proxy
        .as_ref()
        .map(mehh_sandbox::PooledProxyLease::blocked_attempts)
        .unwrap_or_default();
    drop(active_proxy);

    let sandbox = match (sandbox_config, initial_status) {
        (Some(cfg), Some(status)) => Some(ShellSandboxOutcome {
            policy: cfg.policy,
            network: if cfg.policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
                mehh_sandbox::NetworkMode::Full
            } else {
                cfg.network
            },
            status: Some(status),
            blocked_network,
            secrets_redacted,
        }),
        _ => None,
    };

    Ok(ShellOutcome {
        text,
        raw_bytes,
        sent_bytes,
        exit_status,
        aborted_reason,
        sandbox,
    })
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
async fn run_shell_windows_sandboxed(
    spec: CommandSpec,
    cwd: &Path,
    timeout_ms: u64,
    mut deadline: Pin<&mut Sleep>,
    cancel: CancellationToken,
    on_update: Option<AgentToolUpdateCallback>,
    cfg: &mehh_sandbox::SandboxConfig,
    active_proxy: Option<mehh_sandbox::PooledProxyLease>,
) -> Result<ShellOutcome, String> {
    use std::ffi::OsString;
    use std::io::Read;
    use std::os::windows::process::ExitStatusExt;
    use std::sync::Arc;

    let redact_updates = cfg.redact_secrets;
    let cfg_owned = cfg.clone();
    let cwd_owned = cwd.to_path_buf();
    let proxy_args = mehh_sandbox::ProxyPlanArgs::from_proxy(
        active_proxy.as_ref().and_then(|l| l.proxy()),
    );
    let mut spawn_handle = tokio::task::spawn_blocking(move || {
        let plan = mehh_sandbox::build_sandbox_plan(&cfg_owned, &cwd_owned, proxy_args);
        let prepared = plan
            .prepare()
            .map_err(|e| format!("Sandbox setup failed: {e}"))?;
        let os_args: Vec<OsString> = spec.args.iter().map(OsString::from).collect();
        let spawn_opts = mehh_sandbox::backend::windows::WindowsSpawnOptions {
            explicit_env: spec.extra_env,
            ..Default::default()
        };
        mehh_sandbox::backend::windows::spawn_windows_sandboxed(
            std::ffi::OsStr::new(&spec.program),
            &os_args,
            &plan,
            &prepared,
            &spawn_opts,
        )
        .map_err(|e| format!("Sandbox setup failed: {e}"))
    });
    let mut child = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            tokio::spawn(async move {
                if let Ok(Ok(c)) = spawn_handle.await {
                    c.terminate();
                }
            });
            return Ok(make_aborted_outcome(
                "Command aborted".to_string(),
                Some(cfg),
                None,
                active_proxy,
            ));
        }
        _ = &mut deadline => {
            tokio::spawn(async move {
                if let Ok(Ok(c)) = spawn_handle.await {
                    c.terminate();
                }
            });
            return Ok(make_aborted_outcome(
                format!("Command timed out after {timeout_ms}ms"),
                Some(cfg),
                None,
                active_proxy,
            ));
        }
        res = &mut spawn_handle => {
            res.map_err(|e| format!("Sandbox setup task failed: {e}"))??
        }
    };

    let status_snapshot = child.status().clone();
    let stdout_pipe = child.take_stdout();
    let stderr_pipe = child.take_stderr();
    let child_arc = Arc::new(child);
    let mut child_guard = WindowsSandboxedChildGuard::new(Arc::clone(&child_arc));

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let spawn_reader = |pipe_opt: Option<std::fs::File>,
                        tx: tokio::sync::mpsc::Sender<Vec<u8>>| {
        pipe_opt.map(|mut file| {
            std::thread::spawn(move || {
                let mut buf = [0u8; CHUNK_READ_SIZE];
                while let Ok(n) = file.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            })
        })
    };
    let out_thread = spawn_reader(stdout_pipe, tx.clone());
    let err_thread = spawn_reader(stderr_pipe, tx.clone());
    drop(tx);

    let mut wait_handle = tokio::task::spawn_blocking({
        let child_wait = Arc::clone(&child_arc);
        move || child_wait.wait_blocking()
    });

    let half_buf = MAX_STREAMING_PREVIEW_BYTES / 2;
    let mut captured = HeadTailCapture::new(half_buf, half_buf);
    let mut last_update = Instant::now()
        .checked_sub(UPDATE_THROTTLE)
        .unwrap_or_else(Instant::now);

    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut aborted_reason: Option<String> = None;
    let mut rx_closed = false;
    let mut grace: Option<Pin<Box<Sleep>>> = None;
    let mut post_exit_deadline: Option<tokio::time::Instant> = None;
    let mut grace_expired = false;

    loop {
        tokio::select! {
            _ = cancel.cancelled(), if aborted_reason.is_none() => {
                child_arc.terminate();
                aborted_reason = Some("Command aborted".to_string());
                break;
            }
            _ = &mut deadline, if aborted_reason.is_none() && exit_status.is_none() => {
                child_arc.terminate();
                aborted_reason = Some(format!("Command timed out after {timeout_ms}ms"));
                break;
            }
            maybe_chunk = rx.recv(), if !rx_closed => {
                match maybe_chunk {
                    Some(chunk) => {
                        captured.extend(&chunk);
                        if let Some(max_dl) = post_exit_deadline {
                            let next_grace = (tokio::time::Instant::now() + PIPE_GRACE).min(max_dl);
                            grace = Some(Box::pin(tokio::time::sleep_until(next_grace)));
                        }
                        if let Some(cb) = on_update.as_ref() {
                            if last_update.elapsed() >= UPDATE_THROTTLE {
                                cb(mehh_agent::AgentToolResult::text(preview_text_for_update(
                                    &captured.format(),
                                    redact_updates,
                                )));
                                last_update = Instant::now();
                            }
                        }
                    }
                    None => rx_closed = true,
                }
            }
            wait_res = &mut wait_handle, if exit_status.is_none() => {
                match wait_res {
                    Ok(Ok(code)) => {
                        exit_status = Some(std::process::ExitStatus::from_raw(code));
                        let now = tokio::time::Instant::now();
                        let max_dl = now + MAX_POST_EXIT_GRACE;
                        post_exit_deadline = Some(max_dl);
                        grace = Some(Box::pin(tokio::time::sleep_until((now + PIPE_GRACE).min(max_dl))));
                    }
                    Ok(Err(e)) => {
                        child_arc.terminate();
                        drop(rx);
                        let _ = tokio::time::timeout(
                            Duration::from_millis(500),
                            tokio::task::spawn_blocking(move || {
                                if let Some(h) = out_thread { let _ = h.join(); }
                                if let Some(h) = err_thread { let _ = h.join(); }
                            }),
                        )
                        .await;
                        child_guard.disarm();
                        return Err(format!("Failed to wait for command: {e}"));
                    }
                    Err(e) => {
                        child_arc.terminate();
                        drop(rx);
                        let _ = tokio::time::timeout(
                            Duration::from_millis(500),
                            tokio::task::spawn_blocking(move || {
                                if let Some(h) = out_thread { let _ = h.join(); }
                                if let Some(h) = err_thread { let _ = h.join(); }
                            }),
                        )
                        .await;
                        child_guard.disarm();
                        return Err(format!("Command wait task failed: {e}"));
                    }
                }
            }
            _ = wait_grace(&mut grace), if exit_status.is_some() && !rx_closed => {
                child_arc.terminate();
                grace_expired = true;
                break;
            }
        }

        if rx_closed && exit_status.is_some() {
            break;
        }
    }

    while let Ok(chunk) = rx.try_recv() {
        captured.extend(&chunk);
    }
    drop(rx);
    // Terminate any detached descendants in the sandbox Job Object and perform
    // bounded teardown of reader threads and wait handle so Win32 handles close promptly.
    child_arc.terminate();
    child_guard.disarm();
    if exit_status.is_none() {
        let _ = tokio::time::timeout(Duration::from_millis(500), wait_handle).await;
    }
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::task::spawn_blocking(move || {
            if let Some(h) = out_thread {
                let _ = h.join();
            }
            if let Some(h) = err_thread {
                let _ = h.join();
            }
        }),
    )
    .await;

    let raw_bytes = captured.raw_bytes();
    let mut text = captured.format();
    if exit_status.is_some_and(|s| s.code() == Some(mehh_sandbox::STATUS_DLL_INIT_FAILED))
        && captured.is_empty()
    {
        text = format!("[win32 diag: {}]\n{text}", child_arc.diagnostic_context());
    }
    if let Some(reason) = status_snapshot.degraded_reason() {
        text = format!("[sandbox degraded: {reason}]\n{text}");
    }
    let (text, secrets_redacted) = if redact_updates {
        let (redacted, summary) = mehh_sandbox::redact_secrets(&text);
        (redacted, summary.count)
    } else {
        (text, 0)
    };
    let sent_bytes = if raw_bytes == 0 { 0 } else { text.len() };
    if aborted_reason.is_some() || grace_expired {
        if let Some(cb) = on_update.as_ref() {
            if !captured.is_empty() {
                cb(mehh_agent::AgentToolResult::text(text.clone()));
            }
        }
    }

    let blocked_network = active_proxy
        .as_ref()
        .map(mehh_sandbox::PooledProxyLease::blocked_attempts)
        .unwrap_or_default();
    drop(active_proxy);

    Ok(ShellOutcome {
        text,
        raw_bytes,
        sent_bytes,
        exit_status,
        aborted_reason,
        sandbox: Some(ShellSandboxOutcome {
            policy: cfg.policy,
            network: if cfg.policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
                mehh_sandbox::NetworkMode::Full
            } else {
                cfg.network
            },
            status: Some(status_snapshot),
            blocked_network,
            secrets_redacted,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timeout_is_always_milliseconds() {
        let params = json!({ "timeout": 500 }).as_object().unwrap().clone();
        assert_eq!(parse_timeout_ms(&params), 500);
        let params = json!({ "timeoutMs": 2000 }).as_object().unwrap().clone();
        assert_eq!(parse_timeout_ms(&params), 2000);
    }

    #[test]
    fn parse_timeout_ms_ignores_null_alias() {
        let params = json!({ "timeoutMs": null, "timeout": 750 })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(parse_timeout_ms(&params), 750);
    }

    #[test]
    fn zero_timeout_falls_back_to_default() {
        let params = json!({ "timeout": 0 }).as_object().unwrap().clone();
        assert_eq!(parse_timeout_ms(&params), DEFAULT_TIMEOUT_MS);
        let params = json!({}).as_object().unwrap().clone();
        assert_eq!(parse_timeout_ms(&params), DEFAULT_TIMEOUT_MS);
    }

    #[test]
    fn head_tail_capture_preserves_early_errors_past_256kib() {
        let half = MAX_STREAMING_PREVIEW_BYTES / 2;
        let mut cap = HeadTailCapture::new(half, half);
        cap.extend(b"EARLY_COMPILER_ERROR: missing semicolon\n");
        let filler = vec![b'x'; 300 * 1024];
        cap.extend(&filler);
        cap.extend(b"\nLATE_SUMMARY: build failed\n");

        let rendered = cap.format();
        assert!(
            rendered.contains("EARLY_COMPILER_ERROR"),
            "head error must survive >256 KiB output"
        );
        assert!(
            rendered.contains("LATE_SUMMARY"),
            "tail summary must survive >256 KiB output"
        );
        assert!(
            rendered.contains("truncated"),
            "truncation notice must appear"
        );
    }

    #[test]
    fn head_tail_capture_reports_exact_omitted_bytes() {
        let half = MAX_STREAMING_PREVIEW_BYTES / 2;
        let mut cap = HeadTailCapture::new(half, half);
        let total = 300 * 1024;
        cap.extend(&vec![b'a'; total]);

        let rendered = cap.format();
        // Output displays half MAX_OUTPUT_CHARS from head and half from tail.
        let expected_omitted = total - MAX_OUTPUT_CHARS;
        let expected_notice = format!("[truncated {expected_omitted} bytes of middle output]");
        assert!(
            rendered.contains(&expected_notice),
            "expected {expected_notice:?}, got notice in: {:?}",
            rendered
                .lines()
                .find(|l| l.contains("truncated"))
                .unwrap_or("")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_powershell_compat_resolves_system32_binary_when_present() {
        let spec = build_command_spec(ShellKind::WindowsPowerShellCompat, "Write-Output ok");
        if let Ok(root) = std::env::var("SystemRoot") {
            let expected = format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe");
            if Path::new(&expected).is_file() {
                assert_eq!(spec.program, expected);
            }
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_process_tree_guard_kills_child_tree_on_drop() {
        let mut child = tokio::process::Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cmd child");
        let pid = child.id().expect("child pid");
        {
            let _guard = ProcessTreeGuard::from_pid_only(Some(pid));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let status = tokio::time::timeout(Duration::from_secs(3), child.wait())
            .await
            .expect("process tree guard must terminate child promptly on drop")
            .expect("wait on killed child");
        assert!(!status.success(), "killed child should not exit cleanly");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_job_handle_kills_grandchild_after_parent_exits() {
        use std::os::windows::process::CommandExt;
        use tokio::io::AsyncReadExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = tokio::process::Command::new("cmd.exe");
        cmd.args(["/C", "start /B ping -n 30 127.0.0.1 & echo READY"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        cmd.as_std_mut().creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd.spawn().expect("spawn parent cmd");
        let guard = ProcessTreeGuard::new(&child);
        assert!(
            guard.has_windows_job(),
            "WindowsJobHandle::assign_process must succeed on spawned child"
        );

        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut seen = Vec::new();
        let mut tmp = [0u8; 256];
        tokio::time::timeout(Duration::from_secs(3), async {
            while !seen.windows(5).any(|w| w == b"READY") {
                let n = stdout.read(&mut tmp).await.expect("read stdout");
                assert!(n > 0, "stdout closed before READY");
                seen.extend_from_slice(&tmp[..n]);
            }
        })
        .await
        .expect("parent shell must emit READY");

        // Parent cmd.exe exits immediately while grandchild ping.exe stays alive holding stdout.
        let parent_status = tokio::time::timeout(Duration::from_secs(3), child.wait())
            .await
            .expect("parent shell must exit promptly")
            .expect("wait on parent shell");
        assert!(parent_status.success());

        // Dropping ProcessTreeGuard must terminate the surviving grandchild via Job Object,
        // closing the inherited stdout pipe immediately.
        drop(guard);
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), stdout.read_to_end(&mut rest))
            .await
            .expect("Job Object drop must terminate grandchild and close pipe promptly")
            .expect("read stdout to EOF");
    }

    #[test]
    fn cache_opt_clean_terminal_output_strips_ansi_and_collapses_progress_cr() {
        let raw = "\x1b[32mCompiling\x1b[0m \x1b]0;cargo\x07\r\nDownloading 10%\rDownloading 50%\rDownloading 100%\nDone\r";
        let out = format_bash_output(raw.as_bytes());
        assert_eq!(out, "Compiling \nDownloading 100%\nDone");
    }

    #[test]
    fn unterminated_osc_stops_at_newline() {
        let raw = "\x1b]0;unterminated-title\nkept_line\n";
        assert_eq!(clean_terminal_output(raw).as_ref(), "\nkept_line\n");

        let preview = preview_text_for_update(
            "OPENAI_API_KEY=sk-proj-AbCdEf1234567890GhIjKlMnOpQrStUvWxYz",
            true,
        );
        assert!(!preview.contains("sk-proj-"), "{preview}");
        assert!(preview.contains("[REDACTED:env_secret]"), "{preview}");
    }

    #[test]
    fn part2_shell_clean_utf8_timeout_and_exit_suffix_fixes() {
        // DCS, APC, charset 3-byte sequences, and trailing-space CR segment
        let esc = concat!(
            "\x1bPq1234\x1b\\",
            "\x1b_apc-data\x07",
            "\x1b(B",
            "real output\r   \n",
            "line2"
        );
        assert_eq!(clean_terminal_output(esc).as_ref(), "real output\nline2");

        // Float timeout & invalid timeoutMs not masking valid timeout
        let params_float = json!({ "timeout": 5000.0 }).as_object().unwrap().clone();
        assert_eq!(parse_timeout_ms(&params_float), 5000);
        let params_bad_alias = json!({ "timeoutMs": "invalid", "timeout": 3500 })
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(parse_timeout_ms(&params_bad_alias), 3500);

        // UTF-8 multi-byte boundary safety in HeadTailCapture::format
        let mut cap = HeadTailCapture::new(MAX_STREAMING_PREVIEW_BYTES / 2, MAX_STREAMING_PREVIEW_BYTES / 2);
        let prefix = vec![b'a'; (MAX_STREAMING_PREVIEW_BYTES / 2) - 1];
        cap.extend(&prefix);
        cap.extend("é".as_bytes()); // 2-byte UTF-8 splits right across head boundary
        cap.extend(&vec![b'b'; 64 * 1024]);
        let rendered = cap.format();
        assert!(!rendered.contains('\u{FFFD}'), "must not introduce U+FFFD at boundary");

        // PowerShell backtick continuation vs comment/string/escaped-space backtick
        assert!(ends_with_powershell_line_continuation("Write-Output `"));
        assert!(!ends_with_powershell_line_continuation("Write-Output 'ok`'"));
        assert!(!ends_with_powershell_line_continuation("Write-Output ok # trailing `"));
        assert!(!ends_with_powershell_line_continuation("Write-Output ``"));
        assert!(!ends_with_powershell_line_continuation("Write-Output ok` # comment"));
        assert!(!ends_with_powershell_line_continuation("Write-Output ok` "));
        assert!(!ends_with_powershell_line_continuation("Write-Output ok`\n"));
        let spec_comment = build_command_spec(
            ShellKind::WindowsPowerShell,
            "Write-Output ok # trailing `",
        );
        assert!(
            spec_comment
                .args
                .last()
                .unwrap()
                .contains("$LASTEXITCODE"),
            "exit suffix must still be appended after comment backtick"
        );
    }

    #[test]
    fn make_aborted_outcome_leaves_status_none_before_spawn() {
        let cfg = mehh_sandbox::SandboxConfig::default();
        let outcome = make_aborted_outcome("Command aborted".to_string(), Some(&cfg), None, None);
        assert!(outcome.sandbox.as_ref().unwrap().status.is_none());
        let res = finalize_shell_tool_result(outcome, cfg.policy).unwrap();
        let details = res.details.unwrap();
        assert!(details["sandbox"]["status"].is_null());
    }

    #[test]
    fn finalize_shell_tool_result_preserves_sandbox_metadata_on_cancel_and_nonzero() {
        let sb = ShellSandboxOutcome {
            policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
            network: mehh_sandbox::NetworkMode::Allowlist,
            status: Some(mehh_sandbox::SandboxStatus::active("test")),
            blocked_network: vec![mehh_sandbox::BlockedNetworkAttempt {
                host: "evil.example".to_string(),
                port: 443,
                reason: "not allowed".to_string(),
                timestamp_ms: 0,
            }],
            secrets_redacted: 0,
        };
        let cancelled = finalize_shell_tool_result(
            ShellOutcome {
                text: "partial".to_string(),
                raw_bytes: 7,
                sent_bytes: 7,
                exit_status: None,
                aborted_reason: Some("Command aborted".to_string()),
                sandbox: Some(sb),
            },
            mehh_sandbox::SandboxPolicy::WorkspaceWrite,
        )
        .expect("cancelled sandboxed call returns AgentToolResult preserving sandbox details");
        assert_eq!(cancelled.is_error, Some(true));
        let details = cancelled.details.unwrap();
        assert_eq!(details["sandbox"]["blockedNetwork"][0]["host"], "evil.example");
        assert_eq!(details["sandbox"]["violation"]["kind"], "network_blocked");
    }

    #[test]
    fn semantic_compressor_collapses_five_or_more_build_noise_lines() {
        let noise_run: Vec<String> = (1..=6)
            .map(|i| format!("   Compiling crate-{i} v0.1.{i}"))
            .collect();
        let short_run = "   Compiling keep-1 v0.1.0\n   Compiling keep-2 v0.1.0";
        let input = format!("{}\nDone header\n{}\nFinished", noise_run.join("\n"), short_run);
        let compressed = compress_shell_output_semantic(&input, MAX_OUTPUT_CHARS);
        assert!(
            compressed.contains("[... 6 build progress lines collapsed (last: Compiling crate-6 v0.1.6) ...]"),
            "got: {compressed}"
        );
        assert!(compressed.contains("keep-1") && compressed.contains("keep-2"));
        assert!(!compressed.contains("crate-1"));
    }

    #[test]
    fn semantic_compressor_preserves_error_windows_within_budget_and_handles_multibyte_utf8() {
        let mut lines = Vec::new();
        for i in 0..10 {
            lines.push(format!("head line {i}"));
        }
        for i in 0..80 {
            lines.push(format!("verbose diagnostic line {i}: {}", "x".repeat(200)));
        }
        lines.push("context before -1".to_string());
        lines.push(format!("error[E0308]: mismatched types {}", "é".repeat(2200)));
        lines.push("context after +1".to_string());
        for i in 80..140 {
            lines.push(format!("middle noise {i}: {}", "y".repeat(200)));
        }
        lines.push("TAIL_FINAL_LINE".to_string());
        let input = lines.join("\n");
        let compressed = compress_shell_output_semantic(&input, 6000);
        assert!(compressed.contains("head line 0"));
        assert!(compressed.contains("error[E0308]: mismatched types"));
        assert!(compressed.contains("... [line truncated]"));
        assert!(compressed.contains("context before -1"));
        assert!(compressed.contains("context after +1"));
        assert!(compressed.contains("TAIL_FINAL_LINE"));
        assert!(compressed.chars().count() <= 6000 + 256, "len={}", compressed.chars().count());
    }

    #[test]
    fn head_tail_capture_captures_ansi_colored_middle_error_past_256kib() {
        let half = MAX_STREAMING_PREVIEW_BYTES / 2;
        let mut cap = HeadTailCapture::new(half, half);
        cap.extend(b"HEADER: build started\n");
        let filler_line = format!("verbose filler {}\n", "a".repeat(200));
        for _ in 0..800 {
            cap.extend(filler_line.as_bytes());
        }
        cap.extend(b"\x1b[31merror[E0425]\x1b[0m: cannot find value `secret_bug` in middle\n");
        cap.extend(b"  --> src/lib.rs:42:9\n");
        for _ in 0..800 {
            cap.extend(filler_line.as_bytes());
        }
        cap.extend(b"TAIL_MARKER: failed\n");

        let rendered = cap.format();
        assert!(rendered.contains("HEADER: build started"), "{rendered}");
        assert!(
            rendered.contains("error[E0425]: cannot find value `secret_bug` in middle"),
            "ANSI error in dropped middle must be preserved: {rendered}"
        );
        assert!(rendered.contains("--> src/lib.rs:42:9"), "{rendered}");
        assert!(rendered.contains("TAIL_MARKER: failed"), "{rendered}");
        assert!(cap.raw_bytes() > MAX_STREAMING_PREVIEW_BYTES);
    }

    #[test]
    fn finalize_shell_tool_result_records_context_savings_and_redacts_after_compression() {
        let outcome = ShellOutcome {
            text: "compressed output".to_string(),
            raw_bytes: 50_000,
            sent_bytes: 17,
            exit_status: Some(std::process::ExitStatus::default()),
            aborted_reason: None,
            sandbox: None,
        };
        let res = finalize_shell_tool_result(outcome, mehh_sandbox::SandboxPolicy::WorkspaceWrite)
            .expect("ok result");
        let details = res.details.expect("contextSavings details expected");
        assert_eq!(details["contextSavings"]["rawBytes"], 50_000);
        assert_eq!(details["contextSavings"]["sentBytes"], 17);
    }

    #[cfg(windows)]
    #[test]
    fn windows_direct_exec_rejects_metachars_npm_cmd_and_cwd_hijack_sets_pythonutf8() {
        let dir = crate::TempTestDir::new("win_direct_exec_guard");
        let ws = dir.path().join("ws");
        let safe_bin = dir.path().join("safe_bin");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&safe_bin).unwrap();

        std::fs::write(ws.join("git.exe"), b"decoy").unwrap();
        std::fs::write(safe_bin.join("git.exe"), b"real").unwrap();
        std::fs::write(safe_bin.join("python.exe"), b"real").unwrap();
        std::fs::write(safe_bin.join("pytest.exe"), b"real").unwrap();
        std::fs::write(safe_bin.join("npm.cmd"), b"@echo off").unwrap();

        let joined = std::env::join_paths([ws.as_path(), safe_bin.as_path()]).unwrap();
        let path_os = Some(joined.as_os_str());

        let git_spec =
            try_build_windows_direct_exec_spec_with_path("git status -s", &ws, path_os)
                .expect("git direct exec");
        assert!(
            git_spec.program.to_ascii_lowercase().contains("safe_bin"),
            "must skip decoy in cwd and pick safe_bin: {}",
            git_spec.program
        );
        assert_eq!(git_spec.args, vec!["status", "-s"]);
        assert!(git_spec.extra_env.is_empty());

        let py_spec = try_build_windows_direct_exec_spec_with_path("python -V", &ws, path_os)
            .expect("python direct exec");
        assert!(py_spec
            .extra_env
            .contains(&("PYTHONUTF8".to_string(), "1".to_string())));
        let pytest_spec = try_build_windows_direct_exec_spec_with_path("pytest -q", &ws, path_os)
            .expect("pytest direct exec");
        assert!(pytest_spec
            .extra_env
            .contains(&("PYTHONUTF8".to_string(), "1".to_string())));

        for blocked in [
            "npm test",
            "npm.cmd test",
            "git.cmd status",
            "foo.bat",
            "./git status",
            r"safe_bin\git.exe status",
            "git status | cat",
            "git status && dir",
            "git status; dir",
            "git log --format=%H",
            "git commit -m \"hi\"",
            "git commit -m 'hi'",
            "python -c $x",
            "git status > out.txt",
            "rg foo src/*.rs",
            "cargo test=1",
            "git status\nwhoami",
        ] {
            assert!(
                try_build_windows_direct_exec_spec_with_path(blocked, &ws, path_os).is_none(),
                "must fall back to PowerShell for `{blocked}`"
            );
        }

        // Fail closed when cwd cannot be canonicalized.
        let missing_cwd = dir.path().join("does_not_exist");
        assert!(
            try_build_windows_direct_exec_spec_with_path("git status -s", &missing_cwd, path_os)
                .is_none(),
            "must fail closed when cwd does not exist"
        );
    }
}
