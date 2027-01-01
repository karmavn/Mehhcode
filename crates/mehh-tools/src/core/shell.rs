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

const CHUNK_READ_SIZE: usize = 4096;
const MAX_STREAMING_PREVIEW_BYTES: usize = 256 * 1024;
const UPDATE_THROTTLE: Duration = Duration::from_millis(100);
pub(crate) const MAX_OUTPUT_CHARS: usize = 30_000;
pub(crate) const DEFAULT_TIMEOUT_MS: u64 = 120_000;
pub(crate) const MAX_TIMEOUT_MS: u64 = 600_000;
const PIPE_GRACE: Duration = Duration::from_millis(500);
const MAX_POST_EXIT_GRACE: Duration = Duration::from_secs(5);

const UTF8_OUTPUT_PREFIX: &str =
    "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";
const WINDOWS_POWERSHELL_EXIT_SUFFIX: &str =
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
fn parse_timeout_ms(params: &Map<String, Value>) -> u64 {
    params
        .get("timeoutMs")
        .and_then(parse_timeout_value)
        .or_else(|| params.get("timeout").and_then(parse_timeout_value))
        .unwrap_or(DEFAULT_TIMEOUT_MS)
}

fn needs_terminal_clean(raw: &str) -> bool {
    if raw
        .bytes()
        .any(|b| (b < 0x20 && b != b'\n' && b != b'\t') || b == 0x7f)
    {
        return true;
    }
    if raw.is_ascii() {
        return false;
    }
    raw.chars().any(mehh_ai::is_c1_or_bidi_control)
}

pub(crate) fn clean_terminal_output(raw: &str) -> std::borrow::Cow<'_, str> {
    if !needs_terminal_clean(raw) {
        return std::borrow::Cow::Borrowed(raw);
    }

    let mut stripped = mehh_ai::strip_ansi_control_and_bidi(raw, true, true);
    if !stripped.contains('\r') {
        return std::borrow::Cow::Owned(stripped);
    }

    // Normalize CRLF -> LF before running progress-bar `\r` collapse so
    // ordinary CRLF lines do not trigger single-line overwrite stripping.
    if stripped.contains("\r\n") {
        stripped = stripped.replace("\r\n", "\n");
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

const BUILD_NOISE_PREFIXES: &[&str] = &[
    "Compiling ",
    "Downloading ",
    "Downloaded ",
    "Fetching ",
    "Checking ",
    "Fresh ",
    "Updating ",
    "Locking ",
    "Adding ",
];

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
    let trimmed = cleaned_line.trim_start();
    BUILD_NOISE_PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn effective_network_mode(cfg: &mehh_sandbox::SandboxConfig) -> mehh_sandbox::NetworkMode {
    if cfg.policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
        mehh_sandbox::NetworkMode::Full
    } else {
        cfg.network
    }
}

fn truncate_line_chars(line: &str, max_chars: usize, suffix: &str) -> String {
    mehh_ai::truncate_chars_with_suffix(line, max_chars, suffix, false)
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

fn compress_shell_output_semantic(cleaned: &str, max_chars: usize) -> String {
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
        let head_end = pass1
            .char_indices()
            .nth(half)
            .map(|(i, _)| i)
            .unwrap_or(pass1.len());
        let tail_start = pass1
            .char_indices()
            .rev()
            .nth(half.saturating_sub(1))
            .map(|(i, _)| i)
            .unwrap_or(0);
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
        if head_used == 0 && head_budget == 0 {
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
        if tail_used == 0 && tail_budget == 0 {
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

fn format_bash_output_and_truncated(bytes: &[u8]) -> (String, bool) {
    let raw_combined = String::from_utf8_lossy(bytes);
    let combined = clean_terminal_output(&raw_combined);
    let truncated = combined.chars().count() > MAX_OUTPUT_CHARS;
    let compressed = compress_shell_output_semantic(&combined, MAX_OUTPUT_CHARS);
    if compressed.trim().is_empty() {
        ("(no output)".to_string(), truncated)
    } else {
        (compressed, truncated)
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
    cur_stdout_line_buf: Vec<u8>,
    cur_stderr_line_buf: Vec<u8>,
    stdout_followup_remaining: u8,
    stderr_followup_remaining: u8,
    spill_buf: Option<Vec<u8>>,
    spill_stderr_buf: Option<Vec<u8>>,
    spill_cap: usize,
    spill_truncated: bool,
    spill_stderr_truncated: bool,
}

impl HeadTailCapture {
    fn new(head_cap: usize, tail_cap: usize) -> Self {
        Self {
            head: Vec::new(),
            tail: RollingBytes::new(tail_cap),
            head_cap,
            total_bytes: 0,
            priority_lines: Vec::new(),
            cur_stdout_line_buf: Vec::new(),
            cur_stderr_line_buf: Vec::new(),
            stdout_followup_remaining: 0,
            stderr_followup_remaining: 0,
            spill_buf: None,
            spill_stderr_buf: None,
            spill_cap: 0,
            spill_truncated: false,
            spill_stderr_truncated: false,
        }
    }

    fn with_spill_buffer(head_cap: usize, tail_cap: usize, spill_cap: usize) -> Self {
        let mut cap = Self::new(head_cap, tail_cap);
        if spill_cap > 0 {
            cap.spill_buf = Some(Vec::new());
            cap.spill_stderr_buf = Some(Vec::new());
            cap.spill_cap = spill_cap;
        }
        cap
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

    fn process_completed_line(&mut self, is_stderr: bool, record_priority: bool) {
        let (line_buf, followup) = if is_stderr {
            (&mut self.cur_stderr_line_buf, &mut self.stderr_followup_remaining)
        } else {
            (&mut self.cur_stdout_line_buf, &mut self.stdout_followup_remaining)
        };
        if record_priority && self.priority_lines.len() < PRIORITY_CAPTURE_MAX_BYTES {
            let raw = String::from_utf8_lossy(line_buf);
            let cleaned = clean_terminal_output(&raw);
            if line_has_error_marker(&cleaned) {
                Self::push_priority_line(&mut self.priority_lines, &cleaned);
                *followup = PRIORITY_FOLLOWUP_LINES;
            } else if *followup > 0 {
                Self::push_priority_line(&mut self.priority_lines, &cleaned);
                *followup = followup.saturating_sub(1);
            }
        }
        line_buf.clear();
    }

    fn scan_lines(&mut self, is_stderr: bool, mut slice: &[u8], record_priority: bool) {
        while !slice.is_empty() {
            if record_priority && self.priority_lines.len() >= PRIORITY_CAPTURE_MAX_BYTES {
                if is_stderr {
                    self.cur_stderr_line_buf.clear();
                } else {
                    self.cur_stdout_line_buf.clear();
                }
                return;
            }
            let cur_len = if is_stderr {
                self.cur_stderr_line_buf.len()
            } else {
                self.cur_stdout_line_buf.len()
            };
            if let Some(nl) = slice.iter().position(|&b| b == b'\n') {
                let avail = PRIORITY_LINE_MAX_BYTES.saturating_sub(cur_len);
                let take = nl.min(avail);
                if take > 0 {
                    let line_buf = if is_stderr {
                        &mut self.cur_stderr_line_buf
                    } else {
                        &mut self.cur_stdout_line_buf
                    };
                    line_buf.extend_from_slice(&slice[..take]);
                }
                self.process_completed_line(is_stderr, record_priority);
                slice = &slice[nl + 1..];
            } else {
                let avail = PRIORITY_LINE_MAX_BYTES.saturating_sub(cur_len);
                let take = slice.len().min(avail);
                if take > 0 {
                    let line_buf = if is_stderr {
                        &mut self.cur_stderr_line_buf
                    } else {
                        &mut self.cur_stdout_line_buf
                    };
                    line_buf.extend_from_slice(&slice[..take]);
                }
                break;
            }
        }
    }

    #[cfg(test)]
    fn extend(&mut self, chunk: &[u8]) {
        self.extend_stream(false, chunk);
    }

    fn extend_stream(&mut self, is_stderr: bool, chunk: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        let used = self.spill_buf.as_ref().map_or(0, Vec::len)
            .saturating_add(self.spill_stderr_buf.as_ref().map_or(0, Vec::len));
        let remaining = self.spill_cap.saturating_sub(used);
        let (target_buf, trunc_flag) = if is_stderr {
            (self.spill_stderr_buf.as_mut(), &mut self.spill_stderr_truncated)
        } else {
            (self.spill_buf.as_mut(), &mut self.spill_truncated)
        };
        if let Some(buf) = target_buf {
            if remaining > 0 {
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    *trunc_flag = true;
                }
            } else if !chunk.is_empty() {
                *trunc_flag = true;
            }
        }
        if self.head.len() < self.head_cap {
            let take = chunk.len().min(self.head_cap - self.head.len());
            self.head.extend_from_slice(&chunk[..take]);
            self.scan_lines(is_stderr, &chunk[..take], false);
            if take < chunk.len() {
                let rest = &chunk[take..];
                self.tail.extend(rest);
                self.scan_lines(is_stderr, rest, true);
            }
        } else {
            self.tail.extend(chunk);
            self.scan_lines(is_stderr, chunk, true);
        }
    }

    #[cfg(windows)]
    fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    fn format(&self) -> String {
        self.format_with_truncated().0
    }

    /// Formats the preview output and reports whether the full output was truncated/compressed.
    fn format_with_truncated(&self) -> (String, bool) {
        let tail_bytes = self.tail.to_vec();
        let kept = self.head.len().saturating_add(tail_bytes.len());
        if self.total_bytes <= kept {
            let mut combined = Vec::with_capacity(kept);
            combined.extend_from_slice(&self.head);
            combined.extend_from_slice(&tail_bytes);
            return format_bash_output_and_truncated(&combined);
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
            return (compress_shell_output_semantic(&combined, MAX_OUTPUT_CHARS), true);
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
        (
            format!(
                "{}\n\n... [truncated {} bytes of middle output] ...\n\n{}",
                &head_str[..head_end],
                dropped_bytes,
                &tail_str[tail_start..]
            ),
            true,
        )
    }

    /// Builds a single-pass redacted spill payload, redacting stdout and stderr separately
    /// so interleaved chunks can never split a secret across stream boundaries.
    /// Drops any trailing incomplete line/token when capped at `spill_cap` so partial
    /// secrets split across the truncation boundary are never persisted.
    fn build_redacted_spill(&mut self) -> Option<String> {
        let redact_stream = |buf_opt: Option<Vec<u8>>, truncated: bool| -> Option<String> {
            let buf = buf_opt?;
            if buf.is_empty() {
                return None;
            }
            let mut slice = trim_incomplete_trailing_utf8(&buf);
            if truncated {
                slice = trim_to_safe_spill_boundary(slice)?;
            }
            if slice.is_empty() {
                return None;
            }
            let raw = String::from_utf8_lossy(slice);
            let cleaned = clean_terminal_output(&raw);
            let (redacted, _) = mehh_sandbox::redact_secrets(&cleaned);
            (!redacted.is_empty()).then_some(redacted)
        };
        let stdout_redacted = redact_stream(self.spill_buf.take(), self.spill_truncated);
        let stderr_redacted = redact_stream(self.spill_stderr_buf.take(), self.spill_stderr_truncated);
        let mut combined = match (stdout_redacted, stderr_redacted) {
            (Some(out), Some(err)) if out.ends_with('\n') => format!("{out}{err}"),
            (Some(out), Some(err)) => format!("{out}\n{err}"),
            (Some(out), None) => out,
            (None, Some(err)) => err,
            (None, None) => return None,
        };
        if combined.len() > crate::session_spill::MAX_SHELL_SPILL_BYTES {
            let cap = floor_char_boundary(&combined, crate::session_spill::MAX_SHELL_SPILL_BYTES);
            let safe = trim_to_safe_spill_boundary(&combined.as_bytes()[..cap])?;
            let safe_len = safe.len();
            combined.truncate(safe_len);
        }
        (!combined.is_empty()).then_some(combined)
    }
}

fn trim_to_safe_spill_boundary(slice: &[u8]) -> Option<&[u8]> {
    if let Some(last_nl) = slice.iter().rposition(|&b| b == b'\n') {
        if last_nl > 0 {
            return Some(&slice[..=last_nl]);
        }
    }
    if let Some(last_ws) = slice.iter().rposition(|b| b.is_ascii_whitespace()) {
        return (last_ws > 0).then_some(&slice[..=last_ws]);
    }
    None
}

pub(crate) fn format_shell_spill_footer(
    hint: crate::session_spill::SpillAccessHint,
    path: &Path,
    byte_len: usize,
) -> Option<String> {
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();
    let display = path.display();
    match hint {
        crate::session_spill::SpillAccessHint::EagerSessionSearch => Some(format!(
            "\n\n[Full output (redacted, {byte_len} bytes) saved to: {display}. Search with `session_search` (mode: \"search_spill\", spill_file: \"{file_name}\", query: \"...\").]"
        )),
        crate::session_spill::SpillAccessHint::DeferredSessionSearch => Some(format!(
            "\n\n[Full output (redacted, {byte_len} bytes) saved to: {display}. Search with `call_deferred_tool` (name: \"session_search\", arguments: {{\"mode\": \"search_spill\", \"spill_file\": \"{file_name}\", \"query\": \"...\"}}).]"
        )),
        crate::session_spill::SpillAccessHint::DirectPathOnly => Some(format!(
            "\n\n[Full output (redacted, {byte_len} bytes) saved to: {display}. Read directly with `read` at that path.]"
        )),
        crate::session_spill::SpillAccessHint::Disabled => None,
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
        {
            let Ok(canon_cand) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            let cand_norm = crate::core::context::normalize_path_for_comparison(&canon_cand);
            if cand_norm.starts_with(&canon_cwd_norm) {
                continue;
            }
            resolved_program = Some(
                mehh_ai::strip_windows_verbatim_prefix(&candidate.to_string_lossy())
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
            },
            "compact": {
                "type": "boolean",
                "description": "Fold repetitive build/test chatter (Compiling/Downloading/Checking and consecutive duplicate lines) while preserving all errors, warnings, and summary lines (default: false)"
            }
        },
        "required": ["command"]
    })
}

macro_rules! define_shell_tool_struct {
    (
        struct_name: $ToolName:ident,
        kind: $kind_expr:expr,
        guard: $guard_expr:expr
    ) => {
        #[derive(Debug, Clone)]
        pub struct $ToolName {
            pub cwd: std::path::PathBuf,
            pub path_policy: crate::core::context::PathPolicy,
            pub sandbox_config: crate::SharedSandboxConfig,
            pub proxy_pool: std::sync::Arc<mehh_sandbox::ProxyPool>,
            pub shell_jobs: Option<std::sync::Arc<crate::ShellJobs>>,
            pub spill_registry: Option<std::sync::Arc<crate::session_spill::SessionSpillRegistry>>,
            pub spill_hint: crate::session_spill::SpillAccessHint,
        }

        impl $ToolName {
            pub fn new(cwd: std::path::PathBuf) -> Self {
                Self {
                    cwd,
                    path_policy: crate::core::context::PathPolicy::Unrestricted,
                    sandbox_config: std::sync::Arc::new(std::sync::RwLock::new(
                        mehh_sandbox::SandboxConfig::default(),
                    )),
                    proxy_pool: std::sync::Arc::new(mehh_sandbox::ProxyPool::new()),
                    shell_jobs: None,
                    spill_registry: None,
                    spill_hint: crate::session_spill::SpillAccessHint::Disabled,
                }
            }

            pub fn with_path_policy(mut self, policy: crate::core::context::PathPolicy) -> Self {
                self.path_policy = policy;
                self
            }

            /// Replaces `self.sandbox_config` with a detached clone updated to `policy`.
            /// Intended for standalone tools and tests; session-wired builders must use
            /// [`Self::with_sandbox_config`] so runtime `/sandbox` and `/reload` updates stay shared.
            pub fn with_sandbox_policy(mut self, policy: mehh_sandbox::SandboxPolicy) -> Self {
                self.sandbox_config =
                    crate::core::shell::with_sandbox_policy_detached(&self.sandbox_config, policy);
                self
            }

            pub fn with_sandbox_config(
                mut self,
                sandbox_config: crate::SharedSandboxConfig,
            ) -> Self {
                self.sandbox_config = sandbox_config;
                self
            }

            pub fn with_proxy_pool(
                mut self,
                proxy_pool: std::sync::Arc<mehh_sandbox::ProxyPool>,
            ) -> Self {
                self.proxy_pool = proxy_pool;
                self
            }

            pub fn with_spill_registry(
                mut self,
                spill_registry: std::sync::Arc<crate::session_spill::SessionSpillRegistry>,
            ) -> Self {
                self.spill_registry = Some(spill_registry);
                self
            }

            pub fn with_spill_hint(
                mut self,
                spill_hint: crate::session_spill::SpillAccessHint,
            ) -> Self {
                self.spill_hint = spill_hint;
                self
            }

            async fn execute_shell(
                &self,
                tool_call_id: &str,
                params: &serde_json::Map<String, serde_json::Value>,
                cancel: tokio_util::sync::CancellationToken,
                on_update: Option<mehh_agent::AgentToolUpdateCallback>,
            ) -> Result<mehh_agent::AgentToolResult, String> {
                let guard: fn() -> Result<(), String> = $guard_expr;
                guard()?;
                if cancel.is_cancelled() { return Err("Command aborted".to_string()); }
                // Only owned tasks can outlive the caller. Each tool invocation starts once.
                if cfg!(unix) && self.shell_jobs.is_some()
                    && mehh_ai::read_recover(&self.sandbox_config).policy == mehh_sandbox::SandboxPolicy::ReadOnly {
                    let tool = self.clone();
                    let args = params.clone();
                    let call = tool_call_id.to_owned();
                    let signal = tokio_util::sync::CancellationToken::new();
                    let owner = signal.clone();
                    let local = tokio_util::sync::CancellationToken::new();
                    let guard = local.clone().drop_guard();
                    let stop = local.clone();
                    let mut task = tokio::spawn(async move {
                        crate::core::shell::execute_shell_tool(
                            $kind_expr, &tool.cwd, &tool.path_policy, &tool.sandbox_config,
                            Some(&tool.proxy_pool), tool.shell_jobs.as_deref().map(|jobs| (jobs, call.as_str())),
                            Some(owner), tool.spill_registry.as_ref(), tool.spill_hint, &args, local, on_update,
                        ).await
                    });
                    return tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            stop.cancel();
                            task.await.map_err(|_| "Shell task failed".to_string())?
                        }
                        _ = signal.cancelled() => {
                            guard.disarm();
                            let mut result = mehh_agent::AgentToolResult::text("Shell running in background. No result yet.");
                            result.details = Some(serde_json::json!({"shellState":"background"}));
                            Ok(result)
                        }
                        outcome = &mut task => outcome.map_err(|_| "Shell task failed".to_string())?,
                    };
                }
                crate::core::shell::execute_shell_tool(
                    $kind_expr,
                    &self.cwd,
                    &self.path_policy,
                    &self.sandbox_config,
                    Some(&self.proxy_pool),
                    self.shell_jobs.as_deref().map(|jobs| (jobs, tool_call_id)),
                    None,
                    self.spill_registry.as_ref(),
                    self.spill_hint,
                    params,
                    cancel,
                    on_update,
                )
                .await
            }
        }
    };
}
pub(crate) use define_shell_tool_struct;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_shell_tool(
    kind: ShellKind,
    cwd: &Path,
    path_policy: &crate::core::context::PathPolicy,
    sandbox_config: &crate::SharedSandboxConfig,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    registration: Option<(&crate::ShellJobs, &str)>,
    promotion: Option<CancellationToken>,
    spill_registry: Option<&std::sync::Arc<crate::session_spill::SessionSpillRegistry>>,
    spill_hint: crate::session_spill::SpillAccessHint,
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
    let compact = params
        .get("compact")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let sandbox_cfg = mehh_ai::read_recover(sandbox_config).clone();
    let effective_spill = match spill_registry {
        Some(reg) if reg.supports_spill_root() => {
            match reg.effective_hint(spill_hint) {
                crate::session_spill::SpillAccessHint::Disabled => None,
                crate::session_spill::SpillAccessHint::DirectPathOnly => {
                    if path_policy.validate(reg.session_dir()).is_ok() {
                        Some(reg)
                    } else {
                        None
                    }
                }
                crate::session_spill::SpillAccessHint::EagerSessionSearch
                | crate::session_spill::SpillAccessHint::DeferredSessionSearch => Some(reg),
            }
        }
        _ => None,
    };

    let mut job = registration.map(|(jobs, call)| jobs.register(call, &cancel));
    if let (Some(job), Some(signal)) = (&job, &promotion) {
        job.set_owner(signal.clone());
    }
    let cancel = job.as_ref().map_or(cancel, |job| job.cancel.clone());
    // Cumulative stream previews can end mid-secret. Registered shells publish
    // only activity here, with completed, redacted lines available via /jobs.
    let on_update = if job.is_some() {
        on_update.map(|cb| -> AgentToolUpdateCallback {
            std::sync::Arc::new(move |_| {
                if !promotion.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    cb(mehh_agent::AgentToolResult::text("Shell output received"));
                }
            })
        })
    } else {
        on_update
    };
    let (mut outcome, from_readonly_fast_path) = {
        let fast_opt = if !cancel.is_cancelled() {
            if let Some(tokens) = may_be_readonly_micro_command(kind, command) {
                let kind_copy = kind;
                let cwd_copy = cwd.to_path_buf();
                let policy_copy = path_policy.clone();
                let sb_shared = std::sync::Arc::clone(sandbox_config);
                let spill_copy = effective_spill.cloned();
                tokio::task::spawn_blocking(move || {
                    try_run_readonly_micro_command(
                        kind_copy,
                        &cwd_copy,
                        &policy_copy,
                        &sb_shared,
                        &tokens,
                        spill_copy.as_ref(),
                    )
                })
                .await
                .map_err(|e| format!("Micro-command task failed: {e}"))?
            } else {
                None
            }
        } else {
            None
        };
        if let Some(fast_out) = fast_opt {
            (fast_out, true)
        } else {
            let out = run_shell_with_config_and_pool(
                kind,
                cwd,
                command,
                timeout_ms,
                cancel,
                on_update,
                Some(&sandbox_cfg),
                proxy_pool,
                job.as_mut(),
                effective_spill,
            )
            .await?;
            (out, false)
        }
    };

    let job_cancelled = job.as_ref().is_some_and(|job| job.cancel.is_cancelled());
    let cancelled = apply_job_cancellation(&mut outcome, job_cancelled, sandbox_cfg.policy);
    if let Some(mut j) = job {
        j.cancelled = Some(cancelled);
        j.status = if let Some(ref reason) = outcome.aborted_reason {
            if reason.starts_with("Command timed out") {
                "timed out"
            } else {
                "aborted"
            }
        } else if outcome
            .exit_status
            .as_ref()
            .is_some_and(std::process::ExitStatus::success)
        {
            "exited"
        } else {
            "failed"
        };
    }
    if compact && !outcome.text.is_empty() && outcome.text != "(no output)" {
        let folded = fold_compact_shell_output(&outcome.text);
        outcome.sent_bytes = folded.len();
        outcome.text = folded;
    }

    if let (Some(reg), Some(ref path)) = (effective_spill, &outcome.spilled_path) {
        let live_hint = reg.effective_hint(spill_hint);
        let hint_allowed = live_hint != crate::session_spill::SpillAccessHint::DirectPathOnly
            || path_policy.validate(reg.session_dir()).is_ok();
        if hint_allowed {
            if let Some(footer) = format_shell_spill_footer(live_hint, path, outcome.spilled_bytes)
            {
                outcome.text.push_str(&footer);
                outcome.sent_bytes = outcome.text.len();
            }
        }
    }

    if !from_readonly_fast_path {
        crate::core::index::invalidate_workspace_index_for_path(cwd);
    }

    let mut result = finalize_shell_tool_result(outcome, sandbox_cfg.policy)?;
    if cancelled {
        result.details.get_or_insert_with(|| serde_json::json!({}))["cancelled"] = true.into();
    }
    Ok(result)
}

fn is_important_build_line(line: &str) -> bool {
    if line_has_error_marker(line) {
        return true;
    }
    let lower = line.to_ascii_lowercase();
    lower.contains("error")
        || line.contains("--- FAIL:")
        || line.trim_start().starts_with("FAIL ")
        || lower.contains("warning:")
}

fn is_build_chatter_line(trimmed: &str) -> bool {
    BUILD_NOISE_PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn fold_compact_shell_output(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut chatter_run = 0usize;
    let mut prev_line: Option<String> = None;
    let mut dup_run = 0usize;

    let flush_chatter = |out: &mut Vec<String>, count: &mut usize| {
        if *count > 1 {
            out.push(format!("[... {} build progress lines omitted ...]", *count));
        }
        *count = 0;
    };
    let flush_dups = |out: &mut Vec<String>, dup_count: &mut usize| {
        if *dup_count >= 2 {
            out.push(format!("[... repeated {} more times ...]", *dup_count));
        } else if *dup_count == 1 {
            if let Some(last) = out.last().cloned() {
                out.push(last);
            }
        }
        *dup_count = 0;
    };

    let mut single_chatter_buf: Option<String> = None;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if !is_important_build_line(raw_line) && is_build_chatter_line(trimmed) {
            flush_dups(&mut out, &mut dup_run);
            prev_line = None;
            if chatter_run == 0 {
                single_chatter_buf = Some(raw_line.to_string());
            } else {
                single_chatter_buf = None;
            }
            chatter_run += 1;
            continue;
        }
        if chatter_run == 1 {
            if let Some(single) = single_chatter_buf.take() {
                out.push(single);
            }
            chatter_run = 0;
        } else if chatter_run > 1 {
            single_chatter_buf = None;
            flush_chatter(&mut out, &mut chatter_run);
        }

        if prev_line.as_deref() == Some(raw_line) && !is_important_build_line(raw_line) {
            dup_run += 1;
            continue;
        }
        flush_dups(&mut out, &mut dup_run);
        out.push(raw_line.to_string());
        prev_line = Some(raw_line.to_string());
    }
    if chatter_run == 1 {
        if let Some(single) = single_chatter_buf.take() {
            out.push(single);
        }
    } else if chatter_run > 1 {
        flush_chatter(&mut out, &mut chatter_run);
    }
    flush_dups(&mut out, &mut dup_run);
    out.join("\n")
}

const MAX_MICRO_FILE_BYTES: u64 = 4 * 1024 * 1024;

fn may_be_readonly_micro_command(kind: ShellKind, command: &str) -> Option<Vec<String>> {
    if !matches!(kind, ShellKind::PosixSh | ShellKind::WindowsPowerShellCompat) {
        return None;
    }
    let tokens = tokenize_simple_micro_command(command)?;
    if matches!(
        tokens[0].as_str(),
        "pwd" | "true" | "false" | "basename" | "dirname" | "echo" | "wc" | "head" | "tail" | "cat"
    ) {
        Some(tokens)
    } else {
        None
    }
}

fn parse_nonneg_digits(s: &str) -> Option<usize> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<usize>().ok()
}

fn tokenize_simple_micro_command(command: &str) -> Option<Vec<String>> {
    const METACHARS: &[char] = &[
        '|', '&', ';', '<', '>', '`', '$', '(', ')', '{', '}', '#', '\0', '\n', '\r', '*', '?',
        '[', ']', '~', '=', '\\',
    ];
    if command.chars().any(|c| METACHARS.contains(&c)) {
        return None;
    }
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
                in_token = true;
            }
            Some(_) => {
                cur.push(ch);
            }
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                in_token = true;
            }
            None if ch.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            None => {
                cur.push(ch);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens)
    }
}

fn is_sensitive_micro_path(path: &Path) -> bool {
    for c in path.components() {
        let lower = c.as_os_str().to_string_lossy().to_ascii_lowercase();
        // Single source of truth for credential filenames (auth.json,
        // mcp-auth.json, trust.json, .env*, .ssh, .mehh) shared with the
        // write/read path policy; the extra names below only widen the
        // micro fast-path refusal, never narrow it.
        if crate::core::context::is_protected_credential_name(&lower) {
            return true;
        }
        if matches!(
            lower.as_str(),
            ".aws"
                | ".gnupg"
                | ".kube"
                | ".docker"
                | ".netrc"
                | ".npmrc"
                | ".git"
                | "id_rsa"
                | "id_ed25519"
        ) {
            return true;
        }
    }
    false
}

fn read_micro_text_file(
    cwd: &Path,
    path_policy: &crate::core::context::PathPolicy,
    sandbox_config: &crate::SharedSandboxConfig,
    raw_arg: &str,
) -> Option<String> {
    if raw_arg.starts_with('-') {
        return None;
    }
    let canon_cwd = std::fs::canonicalize(cwd).ok()?;
    let resolved = crate::core::context::resolve_read_path(
        cwd,
        path_policy,
        Some(sandbox_config),
        raw_arg,
    )
    .ok()?;
    let canon_resolved = std::fs::canonicalize(&resolved).ok()?;
    let norm_cwd = crate::core::context::normalize_path_for_comparison(&canon_cwd);
    let norm_resolved = crate::core::context::normalize_path_for_comparison(&canon_resolved);
    if !norm_resolved.starts_with(&norm_cwd) {
        return None;
    }
    if is_sensitive_micro_path(Path::new(raw_arg)) || is_sensitive_micro_path(&canon_resolved) {
        return None;
    }
    let meta = std::fs::metadata(&canon_resolved).ok()?;
    if !meta.is_file() || meta.len() > MAX_MICRO_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(&canon_resolved).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn exit_status_for_code(code: i32) -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code as u32)
    }
    #[cfg(not(any(unix, windows)))]
    {
        unreachable!("unsupported platform")
    }
}

fn make_micro_outcome(
    raw_text: String,
    sandbox_cfg: &mehh_sandbox::SandboxConfig,
    exit_status: std::process::ExitStatus,
    spill_registry: Option<&std::sync::Arc<crate::session_spill::SessionSpillRegistry>>,
) -> ShellOutcome {
    let raw_bytes = raw_text.len();
    let cleaned = clean_terminal_output(&raw_text);
    let (redacted, secrets_redacted) = if sandbox_cfg.redact_secrets {
        let (r, summary) = mehh_sandbox::redact_secrets(&cleaned);
        (r, summary.count)
    } else {
        (cleaned.into_owned(), 0)
    };
    let was_truncated = redacted.chars().count() > MAX_OUTPUT_CHARS;
    let mut text = compress_shell_output_semantic(&redacted, MAX_OUTPUT_CHARS);
    if text.trim().is_empty() {
        text = "(no output)".to_string();
    }
    let (spilled_path, spilled_bytes) = if was_truncated {
        if let Some(reg) = spill_registry {
            let len = redacted.len();
            match reg.store(redacted.as_bytes()) {
                Ok(path) => (Some(path), len),
                Err(_) => (None, 0),
            }
        } else {
            (None, 0)
        }
    } else {
        (None, 0)
    };
    let sent_bytes = if raw_bytes == 0 { 0 } else { text.len() };
    ShellOutcome {
        text,
        raw_bytes,
        sent_bytes,
        exit_status: Some(exit_status),
        aborted_reason: None,
        sandbox: Some(ShellSandboxOutcome {
            policy: sandbox_cfg.policy,
            network: effective_network_mode(sandbox_cfg),
            status: None,
            blocked_network: Vec::new(),
            secrets_redacted,
        }),
        spilled_path,
        spilled_bytes,
    }
}

fn try_run_readonly_micro_command(
    kind: ShellKind,
    cwd: &Path,
    path_policy: &crate::core::context::PathPolicy,
    sandbox_config: &crate::SharedSandboxConfig,
    tokens: &[String],
    spill_registry: Option<&std::sync::Arc<crate::session_spill::SessionSpillRegistry>>,
) -> Option<ShellOutcome> {
    if !matches!(kind, ShellKind::PosixSh | ShellKind::WindowsPowerShellCompat) {
        return None;
    }
    if tokens.is_empty() || !cwd.is_dir() {
        return None;
    }
    let sandbox_cfg = mehh_ai::read_recover(sandbox_config).clone();
    if sandbox_cfg.strict {
        return None;
    }
    let cmd = tokens[0].as_str();
    let args = &tokens[1..];

    let output = match cmd {
        "pwd" => {
            if !args.is_empty() {
                return None;
            }
            cwd.to_string_lossy().replace('\\', "/")
        }
        "true" => {
            if !args.is_empty() {
                return None;
            }
            String::new()
        }
        "false" => {
            if !args.is_empty() {
                return None;
            }
            return Some(make_micro_outcome(
                String::new(),
                &sandbox_cfg,
                exit_status_for_code(1),
                spill_registry,
            ));
        }
        "basename" => {
            if args.len() != 1 || args[0].starts_with('-') {
                return None;
            }
            Path::new(&args[0])
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| args[0].clone())
        }
        "dirname" => {
            if args.len() != 1 || args[0].starts_with('-') {
                return None;
            }
            if !args[0].is_empty() && args[0].bytes().all(|b| b == b'/') {
                "/".to_string()
            } else {
                Path::new(&args[0])
                    .parent()
                    .map(|p| {
                        let s = p.to_string_lossy().replace('\\', "/");
                        if s.is_empty() {
                            ".".to_string()
                        } else {
                            s
                        }
                    })
                    .unwrap_or_else(|| ".".to_string())
            }
        }
        "echo" => {
            let (no_nl, rest) = if args.first().is_some_and(|a| a == "-n") {
                (true, &args[1..])
            } else {
                (false, args)
            };
            if rest.iter().any(|a| a.starts_with('-')) {
                return None;
            }
            let joined = rest.join(" ");
            if no_nl {
                joined
            } else {
                format!("{joined}\n")
            }
        }
        "wc" => {
            let mut lines_flag = false;
            let mut words_flag = false;
            let mut bytes_flag = false;
            let mut files = Vec::new();
            for a in args {
                match a.as_str() {
                    "-l" => lines_flag = true,
                    "-w" => words_flag = true,
                    "-c" => bytes_flag = true,
                    s if s.starts_with('-') => return None,
                    _ => files.push(a.as_str()),
                }
            }
            if files.is_empty() {
                return None;
            }
            if !lines_flag && !words_flag && !bytes_flag {
                lines_flag = true;
                words_flag = true;
                bytes_flag = true;
            }
            let multi = files.len() > 1;
            let mut total_lc = 0usize;
            let mut total_wc = 0usize;
            let mut total_bc = 0usize;
            let mut out_lines = Vec::with_capacity(files.len() + usize::from(multi));
            for f in files {
                let text = read_micro_text_file(cwd, path_policy, sandbox_config, f)?;
                let lc = text.bytes().filter(|&b| b == b'\n').count();
                let wc_cnt = text.split_whitespace().count();
                let bc = text.len();
                total_lc = total_lc.saturating_add(lc);
                total_wc = total_wc.saturating_add(wc_cnt);
                total_bc = total_bc.saturating_add(bc);
                let mut parts = Vec::new();
                if lines_flag {
                    parts.push(lc.to_string());
                }
                if words_flag {
                    parts.push(wc_cnt.to_string());
                }
                if bytes_flag {
                    parts.push(bc.to_string());
                }
                out_lines.push(format!("{} {f}", parts.join(" ")));
            }
            if multi {
                let mut parts = Vec::new();
                if lines_flag {
                    parts.push(total_lc.to_string());
                }
                if words_flag {
                    parts.push(total_wc.to_string());
                }
                if bytes_flag {
                    parts.push(total_bc.to_string());
                }
                out_lines.push(format!("{} total", parts.join(" ")));
            }
            out_lines.join("\n")
        }
        "head" | "tail" => {
            let is_head = cmd == "head";
            let mut count: usize = 10;
            let mut files = Vec::new();
            let mut i = 0;
            while i < args.len() {
                let a = args[i].as_str();
                if a == "-n" {
                    let n_str = args.get(i + 1)?;
                    count = parse_nonneg_digits(n_str)?;
                    i += 2;
                } else if let Some(rest) = a.strip_prefix("-n") {
                    count = parse_nonneg_digits(rest)?;
                    i += 1;
                } else if let Some(rest) = a.strip_prefix('-') {
                    count = parse_nonneg_digits(rest)?;
                    i += 1;
                } else {
                    files.push(a);
                    i += 1;
                }
            }
            if files.len() != 1 {
                return None;
            }
            let text = read_micro_text_file(cwd, path_policy, sandbox_config, files[0])?;
            let all_lines: Vec<&str> = text.lines().collect();
            let slice = if is_head {
                &all_lines[..count.min(all_lines.len())]
            } else {
                let start = all_lines.len().saturating_sub(count);
                &all_lines[start..]
            };
            slice.join("\n")
        }
        "cat" => {
            let mut number_lines = false;
            let mut files = Vec::new();
            for a in args {
                match a.as_str() {
                    "-n" => number_lines = true,
                    s if s.starts_with('-') => return None,
                    _ => files.push(a.as_str()),
                }
            }
            if files.is_empty() {
                return None;
            }
            let mut out = String::new();
            let mut total_bytes = 0usize;
            let mut line_num = 1usize;
            for f in files {
                let text = read_micro_text_file(cwd, path_policy, sandbox_config, f)?;
                total_bytes = total_bytes.saturating_add(text.len());
                if total_bytes as u64 > MAX_MICRO_FILE_BYTES {
                    return None;
                }
                if number_lines {
                    for l in text.lines() {
                        out.push_str(&format!("{line_num:>6}\t{l}\n"));
                        line_num += 1;
                    }
                } else {
                    out.push_str(&text);
                }
            }
            out
        }
        _ => return None,
    };

    Some(make_micro_outcome(
        output,
        &sandbox_cfg,
        exit_status_for_code(0),
        spill_registry,
    ))
}

pub struct ShellOutcome {
    pub text: String,
    pub raw_bytes: usize,
    pub sent_bytes: usize,
    pub exit_status: Option<std::process::ExitStatus>,
    pub aborted_reason: Option<String>,
    pub sandbox: Option<ShellSandboxOutcome>,
    pub spilled_path: Option<std::path::PathBuf>,
    pub spilled_bytes: usize,
}

fn attach_shell_details(
    base: Option<serde_json::Value>,
    raw_bytes: usize,
    sent_bytes: usize,
    spilled_path: Option<&Path>,
) -> Option<serde_json::Value> {
    let mut details = attach_context_savings_details(base, raw_bytes, sent_bytes);
    if let Some(path) = spilled_path {
        let path_val = serde_json::Value::String(path.to_string_lossy().to_string());
        match details {
            Some(serde_json::Value::Object(ref mut obj)) => {
                obj.insert("spilledPath".to_string(), path_val);
            }
            None => {
                details = Some(serde_json::json!({ "spilledPath": path_val }));
            }
            _ => {}
        }
    }
    details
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
        other => other.or_else(|| Some(serde_json::json!({ "contextSavings": savings }))),
    }
}

fn outcome_exit_code(exit_status: Option<&std::process::ExitStatus>) -> Option<i32> {
    exit_status.and_then(|s| {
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
    })
}

fn apply_job_cancellation(
    outcome: &mut ShellOutcome,
    job_cancelled: bool,
    sandbox_policy: mehh_sandbox::SandboxPolicy,
) -> bool {
    // Only cancel-suppress outcomes that were actually aborted or lacked an exit status;
    // do not discard completed exit output if cancellation arrived after the child exited.
    if !job_cancelled || (outcome.aborted_reason.is_none() && outcome.exit_status.is_some()) {
        return false;
    }
    let blocked_network = outcome
        .sandbox
        .as_ref()
        .map(|s| s.blocked_network.as_slice())
        .unwrap_or(&[]);
    let exit_code = outcome_exit_code(outcome.exit_status.as_ref());
    let is_sandbox_denial = if sandbox_policy == mehh_sandbox::SandboxPolicy::DangerFullAccess {
        false
    } else if exit_code.is_some() {
        mehh_sandbox::classify_violation(&outcome.text, exit_code, blocked_network).is_some()
    } else {
        // Without an exit status, generic phrases like "permission denied" are too noisy
        // on cancelled commands; require blocked network attempts, explicit wrapper markers,
        // or high-confidence Windows Job Object limit markers.
        !blocked_network.is_empty() || {
            let low = outcome.text.to_ascii_lowercase();
            low.contains("bwrap:")
                || low.contains("sandbox-exec:")
                || low.contains("x-mehh-sandbox-blocked")
                || low.contains("blocked by mehhcode sandbox")
                || low.contains("status_commitment_limit")
                || low.contains("0xc000012d")
                || low.contains("activeprocesslimit")
        }
    };
    if outcome.aborted_reason.is_none() {
        outcome.aborted_reason = Some("Command aborted".into());
    }
    if !is_sandbox_denial {
        outcome.text = "(no output)".into();
        outcome.raw_bytes = 0;
        outcome.sent_bytes = 0;
        outcome.spilled_path = None;
        outcome.spilled_bytes = 0;
    }
    true
}

fn finalize_shell_tool_result(
    outcome: ShellOutcome,
    sandbox_policy: mehh_sandbox::SandboxPolicy,
) -> Result<mehh_agent::AgentToolResult, String> {
    let raw_bytes = outcome.raw_bytes;
    let sent_bytes = outcome.sent_bytes;
    let exit_code = outcome_exit_code(outcome.exit_status.as_ref());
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
        if let Some(ref v) = violation {
            body.push('\n');
            body.push_str(&v.remediation_hint);
        }
        let mut res = mehh_agent::AgentToolResult::text(body);
        res.details = attach_shell_details(
            sandbox_details,
            raw_bytes,
            sent_bytes,
            outcome.spilled_path.as_deref(),
        );
        res.details.get_or_insert_with(|| serde_json::json!({}))["shellState"] = "interrupted".into();
        res.is_error = Some(true);
        return Ok(res);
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
            if sandbox_details.is_some() || violation.is_some() {
                let mut body = format!("Command {status_desc}:\n{}", outcome.text);
                if let Some(ref v) = violation {
                    body.push('\n');
                    body.push_str(&v.remediation_hint);
                }
                let mut res = mehh_agent::AgentToolResult::text(body);
                res.details = attach_shell_details(
                    sandbox_details,
                    raw_bytes,
                    sent_bytes,
                    outcome.spilled_path.as_deref(),
                );
                res.is_error = Some(true);
                Ok(res)
            } else {
                Err(format!("Command {status_desc}:\n{}", outcome.text))
            }
        }
        Some(_) => {
            let mut res = mehh_agent::AgentToolResult::text(outcome.text);
            res.details = attach_shell_details(
                sandbox_details,
                raw_bytes,
                sent_bytes,
                outcome.spilled_path.as_deref(),
            );
            Ok(res)
        }
        None => {
            if sandbox_details.is_some() {
                let mut res =
                    mehh_agent::AgentToolResult::text("Command finished without exit status");
                res.details = attach_shell_details(
                    sandbox_details,
                    raw_bytes,
                    sent_bytes,
                    outcome.spilled_path.as_deref(),
                );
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
        network: effective_network_mode(cfg),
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
        spilled_path: None,
        spilled_bytes: 0,
    }
}

/// Shared subprocess engine: detached stdin, platform-correct process-tree
/// termination, UTF-8-safe bounded capture, and a short grace period for
/// background children that keep the output pipe open after the shell exits.
#[allow(clippy::too_many_arguments)]
async fn run_shell_with_config_and_pool(
    kind: ShellKind,
    cwd: &Path,
    command: &str,
    timeout_ms: u64,
    cancel: CancellationToken,
    on_update: Option<AgentToolUpdateCallback>,
    sandbox_config: Option<&mehh_sandbox::SandboxConfig>,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    job: Option<&mut crate::shell_jobs::Job<'_>>,
    spill_registry: Option<&std::sync::Arc<crate::session_spill::SessionSpillRegistry>>,
) -> Result<ShellOutcome, String> {
    #[cfg(windows)]
    let spec = if matches!(
        kind,
        ShellKind::WindowsPowerShellCompat | ShellKind::WindowsPowerShell
    ) {
        let cmd_owned = command.to_string();
        let cwd_owned = cwd.to_path_buf();
        tokio::task::spawn_blocking(move || {
            try_build_windows_direct_exec_spec(&cmd_owned, &cwd_owned)
        })
        .await
        .ok()
        .flatten()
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
        job,
        spill_registry,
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
    run_program_sandboxed_with_env(
        program,
        args,
        cwd,
        timeout_ms,
        cancel,
        sandbox_config,
        proxy_pool,
        Vec::new(),
    )
    .await
}

/// Runs a fixed-argument program inside the sandbox with explicit extra environment variables.
#[allow(clippy::too_many_arguments)]
pub async fn run_program_sandboxed_with_env(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
    cancel: CancellationToken,
    sandbox_config: Option<&mehh_sandbox::SandboxConfig>,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    extra_env: Vec<(String, String)>,
) -> Result<ShellOutcome, String> {
    let spec = CommandSpec {
        program: program.to_string(),
        args: args.to_vec(),
        extra_env,
    };
    run_command_spec_with_config(
        spec,
        cwd,
        timeout_ms,
        cancel,
        None,
        sandbox_config,
        proxy_pool,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_command_spec_with_config(
    spec: CommandSpec,
    cwd: &Path,
    timeout_ms: u64,
    cancel: CancellationToken,
    on_update: Option<AgentToolUpdateCallback>,
    sandbox_config: Option<&mehh_sandbox::SandboxConfig>,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    mut job: Option<&mut crate::shell_jobs::Job<'_>>,
    spill_registry: Option<&std::sync::Arc<crate::session_spill::SessionSpillRegistry>>,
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
            job,
            spill_registry,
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
    if let Some(j) = job.as_deref() {
        j.set_active(cfg!(unix) && initial_status.as_ref().is_some_and(|s| s.is_active())
            && sandbox_config.is_some_and(|cfg| cfg.policy == mehh_sandbox::SandboxPolicy::ReadOnly));
    }
    #[cfg(not(any(unix, windows)))]
    let spawn_pid = child.id();

    let (tx, mut rx) = tokio::sync::mpsc::channel::<(bool, Vec<u8>)>(64);
    let mut out_handle = AbortOnDrop(child.stdout.take().map(|mut pipe| {
        let tx_out = tx.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; CHUNK_READ_SIZE];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if tx_out.send((false, buf[..n].to_vec())).await.is_err() {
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
                if tx_err.send((true, buf[..n].to_vec())).await.is_err() {
                    break;
                }
            }
        })
    }));
    drop(tx);

    let SubprocessStreamResult {
        mut captured,
        exit_status,
        action,
    } = {
        let wait_fut = async {
            child
                .wait()
                .await
                .map_err(|e| format!("Failed to wait for command: {e}"))
        };
        drive_subprocess_streaming(
            &mut rx,
            deadline,
            &cancel,
            on_update.as_ref(),
            redact_updates,
            job.as_deref_mut(),
            spill_registry.is_some(),
            wait_fut,
        )
        .await?
    };

    if let Some(j) = job.as_deref_mut() { j.set_active(false); }
    if action.interrupted() {
        #[cfg(any(unix, windows))]
        terminate_guarded_tree(&mut child, &mut pg_guard).await;
        #[cfg(not(any(unix, windows)))]
        kill_process_tree(&mut child, spawn_pid).await;
    }

    // Drain chunks already buffered before break (timeout, cancel, or pipe grace)
    // so partial output emitted just before termination is never lost.
    while let Ok((is_stderr, chunk)) = rx.try_recv() {
        if let Some(job) = job.as_deref_mut() {
            job.push(is_stderr, &chunk);
        }
        captured.extend_stream(is_stderr, &chunk);
    }

    if action.interrupted() {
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

    Ok(build_subprocess_shell_outcome(
        captured,
        exit_status,
        action,
        timeout_ms,
        SubprocessOutcomeMeta {
            diagnostic_prefix: None,
            sandbox_config,
            initial_status,
            active_proxy,
            redact_updates,
            on_update: on_update.as_ref(),
            spill_registry,
        },
    )
    .await)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectAction {
    Completed,
    Cancelled,
    TimedOut,
    GraceExpired,
}

impl SelectAction {
    fn interrupted(self) -> bool {
        self != Self::Completed
    }

    fn aborted_reason(self, timeout_ms: u64) -> Option<String> {
        match self {
            Self::Cancelled => Some("Command aborted".to_string()),
            Self::TimedOut => Some(format!("Command timed out after {timeout_ms}ms")),
            Self::Completed | Self::GraceExpired => None,
        }
    }
}

struct SubprocessStreamResult {
    captured: HeadTailCapture,
    exit_status: Option<std::process::ExitStatus>,
    action: SelectAction,
}

struct SubprocessOutcomeMeta<'a> {
    diagnostic_prefix: Option<String>,
    sandbox_config: Option<&'a mehh_sandbox::SandboxConfig>,
    initial_status: Option<mehh_sandbox::SandboxStatus>,
    active_proxy: Option<mehh_sandbox::PooledProxyLease>,
    redact_updates: bool,
    on_update: Option<&'a AgentToolUpdateCallback>,
    spill_registry: Option<&'a std::sync::Arc<crate::session_spill::SessionSpillRegistry>>,
}

#[allow(clippy::too_many_arguments)]
async fn drive_subprocess_streaming<W>(
    rx: &mut tokio::sync::mpsc::Receiver<(bool, Vec<u8>)>,
    mut deadline: Pin<&mut Sleep>,
    cancel: &CancellationToken,
    on_update: Option<&AgentToolUpdateCallback>,
    redact_updates: bool,
    mut job: Option<&mut crate::shell_jobs::Job<'_>>,
    enable_spill_buffer: bool,
    wait_fut: W,
) -> Result<SubprocessStreamResult, String>
where
    W: std::future::Future<Output = Result<std::process::ExitStatus, String>>,
{
    let half_buf = MAX_STREAMING_PREVIEW_BYTES / 2;
    let mut captured = if enable_spill_buffer {
        HeadTailCapture::with_spill_buffer(
            half_buf,
            half_buf,
            crate::session_spill::MAX_SHELL_SPILL_BYTES,
        )
    } else {
        HeadTailCapture::new(half_buf, half_buf)
    };
    let mut last_update = Instant::now()
        .checked_sub(UPDATE_THROTTLE)
        .unwrap_or_else(Instant::now);

    let mut exit_status = None;
    let mut rx_closed = false;
    let mut grace: Option<Pin<Box<Sleep>>> = None;
    let mut post_exit_deadline: Option<tokio::time::Instant> = None;
    let mut action = SelectAction::Completed;

    tokio::pin!(wait_fut);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                action = if exit_status.is_some() {
                    SelectAction::GraceExpired
                } else {
                    SelectAction::Cancelled
                };
                break;
            }
            _ = &mut deadline, if exit_status.is_none() => {
                action = SelectAction::TimedOut;
                break;
            }
            maybe_chunk = rx.recv(), if !rx_closed => {
                match maybe_chunk {
                    Some((is_stderr, chunk)) => {
                        if let Some(job) = job.as_deref_mut() {
                            job.push(is_stderr, &chunk);
                        }
                        captured.extend_stream(is_stderr, &chunk);
                        if let Some(max_dl) = post_exit_deadline {
                            let next_grace = (tokio::time::Instant::now() + PIPE_GRACE).min(max_dl);
                            grace = Some(Box::pin(tokio::time::sleep_until(next_grace)));
                        }
                        if let Some(cb) = on_update {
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
            status = &mut wait_fut, if exit_status.is_none() => {
                match status {
                    Ok(s) => {
                        exit_status = Some(s);
                        let now = tokio::time::Instant::now();
                        let max_dl = now + MAX_POST_EXIT_GRACE;
                        post_exit_deadline = Some(max_dl);
                        grace = Some(Box::pin(tokio::time::sleep_until((now + PIPE_GRACE).min(max_dl))));
                    }
                    Err(e) => return Err(e),
                }
            }
            _ = wait_grace(&mut grace), if exit_status.is_some() && !rx_closed => {
                action = SelectAction::GraceExpired;
                break;
            }
        }

        if rx_closed && exit_status.is_some() {
            break;
        }
    }

    Ok(SubprocessStreamResult {
        captured,
        exit_status,
        action,
    })
}

async fn build_subprocess_shell_outcome(
    mut captured: HeadTailCapture,
    exit_status: Option<std::process::ExitStatus>,
    action: SelectAction,
    timeout_ms: u64,
    meta: SubprocessOutcomeMeta<'_>,
) -> ShellOutcome {
    let raw_bytes = captured.raw_bytes();
    let (mut text, was_truncated) = captured.format_with_truncated();
    let (spilled_path, spilled_bytes) = if was_truncated {
        if let Some(reg) = meta.spill_registry.cloned() {
            tokio::task::spawn_blocking(move || {
                if let Some(redacted_spill) = captured.build_redacted_spill() {
                    let len = redacted_spill.len();
                    match reg.store(redacted_spill.as_bytes()) {
                        Ok(path) => (Some(path), len),
                        Err(_) => (None, 0),
                    }
                } else {
                    (None, 0)
                }
            })
            .await
            .unwrap_or((None, 0))
        } else {
            (None, 0)
        }
    } else {
        (None, 0)
    };
    if let Some(diag) = meta.diagnostic_prefix {
        text = format!("{diag}\n{text}");
    }
    if let Some(reason) = meta
        .initial_status
        .as_ref()
        .and_then(|s| s.degraded_reason())
    {
        text = format!("[sandbox degraded: {reason}]\n{text}");
    }
    let (text, secrets_redacted) = if meta.redact_updates {
        let (redacted, summary) = mehh_sandbox::redact_secrets(&text);
        (redacted, summary.count)
    } else {
        (text, 0)
    };
    let sent_bytes = if raw_bytes == 0 { 0 } else { text.len() };

    if action.interrupted() {
        if let Some(cb) = meta.on_update {
            if raw_bytes != 0 {
                cb(mehh_agent::AgentToolResult::text(text.clone()));
            }
        }
    }

    let blocked_network = meta
        .active_proxy
        .as_ref()
        .map(mehh_sandbox::PooledProxyLease::blocked_attempts)
        .unwrap_or_default();
    drop(meta.active_proxy);

    let sandbox = match (meta.sandbox_config, meta.initial_status) {
        (Some(cfg), Some(status)) => Some(ShellSandboxOutcome {
            policy: cfg.policy,
            network: effective_network_mode(cfg),
            status: Some(status),
            blocked_network,
            secrets_redacted,
        }),
        _ => None,
    };

    ShellOutcome {
        text,
        raw_bytes,
        sent_bytes,
        exit_status,
        aborted_reason: action.aborted_reason(timeout_ms),
        sandbox,
        spilled_path,
        spilled_bytes,
    }
}

#[cfg(windows)]
async fn join_win_reader_threads(
    out_thread: Option<std::thread::JoinHandle<()>>,
    err_thread: Option<std::thread::JoinHandle<()>>,
) {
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
    mut job: Option<&mut crate::shell_jobs::Job<'_>>,
    spill_registry: Option<&std::sync::Arc<crate::session_spill::SessionSpillRegistry>>,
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

    let (tx, mut rx) = tokio::sync::mpsc::channel::<(bool, Vec<u8>)>(64);
    let spawn_reader = |pipe_opt: Option<std::fs::File>,
                        is_stderr: bool,
                        tx: tokio::sync::mpsc::Sender<(bool, Vec<u8>)>| {
        pipe_opt.map(|mut file| {
            std::thread::spawn(move || {
                let mut buf = [0u8; CHUNK_READ_SIZE];
                while let Ok(n) = file.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if tx.blocking_send((is_stderr, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            })
        })
    };
    let out_thread = spawn_reader(stdout_pipe, false, tx.clone());
    let err_thread = spawn_reader(stderr_pipe, true, tx.clone());
    drop(tx);

    let mut wait_handle = tokio::task::spawn_blocking({
        let child_wait = Arc::clone(&child_arc);
        move || child_wait.wait_blocking()
    });

    let stream_res = {
        let wait_fut = async {
            match (&mut wait_handle).await {
                Ok(Ok(code)) => Ok(std::process::ExitStatus::from_raw(code)),
                Ok(Err(e)) => Err(format!("Failed to wait for command: {e}")),
                Err(e) => Err(format!("Command wait task failed: {e}")),
            }
        };
        drive_subprocess_streaming(
            &mut rx,
            deadline,
            &cancel,
            on_update.as_ref(),
            redact_updates,
            job.as_deref_mut(),
            spill_registry.is_some(),
            wait_fut,
        )
        .await
    };

    let SubprocessStreamResult {
        mut captured,
        exit_status,
        action,
    } = match stream_res {
        Ok(res) => res,
        Err(err) => {
            child_arc.terminate();
            drop(rx);
            join_win_reader_threads(out_thread, err_thread).await;
            child_guard.disarm();
            return Err(err);
        }
    };

    while let Ok((is_stderr, chunk)) = rx.try_recv() {
        if let Some(job) = job.as_deref_mut() {
            job.push(is_stderr, &chunk);
        }
        captured.extend_stream(is_stderr, &chunk);
    }
    drop(rx);
    // Terminate any detached descendants in the sandbox Job Object and perform
    // bounded teardown of reader threads and wait handle so Win32 handles close promptly.
    child_arc.terminate();
    child_guard.disarm();
    if exit_status.is_none() {
        let _ = tokio::time::timeout(Duration::from_millis(500), wait_handle).await;
    }
    join_win_reader_threads(out_thread, err_thread).await;

    let diagnostic_prefix = if exit_status
        .is_some_and(|s| s.code() == Some(mehh_sandbox::STATUS_DLL_INIT_FAILED))
        && captured.is_empty()
    {
        Some(format!("[win32 diag: {}]", child_arc.diagnostic_context()))
    } else {
        None
    };

    Ok(build_subprocess_shell_outcome(
        captured,
        exit_status,
        action,
        timeout_ms,
        SubprocessOutcomeMeta {
            diagnostic_prefix,
            sandbox_config: Some(cfg),
            initial_status: Some(status_snapshot),
            active_proxy,
            redact_updates,
            on_update: on_update.as_ref(),
            spill_registry,
        },
    )
    .await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn shell_job_timeout_and_cancel_have_one_outcome() {
        let jobs = crate::ShellJobs::default();
        let mut job = jobs.register("race", &CancellationToken::new());
        let token = job.cancel.clone();
        let (_tx, mut rx) = tokio::sync::mpsc::channel(1);
        let deadline = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(deadline);
        deadline.as_mut().await;
        assert!(jobs.stop(jobs.active()[0].id));
        let result = drive_subprocess_streaming(
            &mut rx, deadline, &token, None, true, Some(&mut job), false, std::future::pending(),
        ).await.unwrap();
        assert!(matches!(result.action, SelectAction::Cancelled | SelectAction::TimedOut));
        drop(job);
        assert!(jobs.active().is_empty());
    }

    #[tokio::test]
    async fn cancel_during_post_exit_grace_preserves_exit_status_and_output() {
        use std::future::Future;
        let cancel = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tx.send((false, b"done\n".to_vec())).await.unwrap();
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);

        let mut fut = Box::pin(drive_subprocess_streaming(
            &mut rx,
            deadline,
            &cancel,
            None,
            true,
            None,
            false,
            std::future::ready(Ok(exit_status_for_code(0))),
        ));
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        assert!(
            fut.as_mut().poll(&mut cx).is_pending(),
            "stream should wait in post-exit grace while pipe sender stays open"
        );

        // Cancel arrives after child exited (exit_status is already Some(0)).
        cancel.cancel();
        let result = fut.await.unwrap();
        assert!(matches!(result.action, SelectAction::GraceExpired));
        assert!(result.action.interrupted());
        assert!(result.action.aborted_reason(10_000).is_none());
        assert_eq!(result.exit_status.and_then(|s| s.code()), Some(0));
        let (text, _) = result.captured.format_with_truncated();
        assert_eq!(text, "done\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_job_stop_reaps_child_holding_pipe() {
        use mehh_agent::AgentTool;
        let cwd = crate::TempTestDir::new("shell_job_pipe");
        let mut tool = crate::BashTool::new(cwd.path().to_path_buf());
        let jobs = std::sync::Arc::new(crate::ShellJobs::default());
        tool.shell_jobs = Some(jobs.clone());
        let params = json!({"command": "(sleep 2; touch survived) & echo ready; wait"});
        let run = tool.execute("pipe", params.as_object().unwrap().clone(), CancellationToken::new(), None);
        tokio::pin!(run);
        tokio::select! {
            _ = &mut run => panic!("shell finished before stop"),
            _ = async {
                loop {
                    if let Some(job) = jobs.active().first() {
                        if jobs.tail(job.id).unwrap().contains("ready") {
                            assert!(jobs.stop(job.id));
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        assert_eq!(run.await.unwrap().is_error, Some(true));
        tokio::time::sleep(Duration::from_millis(2200)).await;
        assert!(!cwd.path().join("survived").exists());
    }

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
        let out = format_bash_output_and_truncated(raw.as_bytes()).0;
        assert_eq!(out, "Compiling \nDownloading 100%\nDone");
    }

    #[test]
    fn unterminated_osc_stops_at_newline() {
        let raw = "\x1b]0;unterminated-title\nkept_line\n";
        assert_eq!(clean_terminal_output(raw).as_ref(), "\nkept_line\n");

        let long_osc = format!("\x1b]0;{}TAIL", "x".repeat(1200));
        assert!(clean_terminal_output(&long_osc).ends_with("TAIL"));

        let no_esc_ctrl = "clean\x00\x08\x7f\u{0085}\u{202E}\u{2066}_end";
        assert_eq!(clean_terminal_output(no_esc_ctrl).as_ref(), "clean_end");

        let crlf_and_progress = "first\r\nsecond\r\n10%\r50%\r100%\r\n";
        assert_eq!(
            clean_terminal_output(crlf_and_progress).as_ref(),
            "first\nsecond\n100%\n"
        );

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
                spilled_path: None,
                spilled_bytes: 0,
            },
            mehh_sandbox::SandboxPolicy::WorkspaceWrite,
        )
        .expect("cancelled sandboxed call returns AgentToolResult preserving sandbox details");
        assert_eq!(cancelled.is_error, Some(true));
        let details = cancelled.details.unwrap();
        assert_eq!(details["shellState"], "interrupted");
        assert_eq!(details["sandbox"]["blockedNetwork"][0]["host"], "evil.example");
        assert_eq!(details["sandbox"]["violation"]["kind"], "network_blocked");
    }

    #[test]
    fn apply_job_cancellation_preserves_post_exit_output_and_clears_active_cancel_spill() {
        let spill = std::path::PathBuf::from("/tmp/mehh-test-spill.log");

        // 1. Turn cancel arrived after child already exited cleanly: keep output and spill.
        let mut completed = ShellOutcome {
            text: "all tests passed".to_string(),
            raw_bytes: 2048,
            sent_bytes: 16,
            exit_status: Some(exit_status_for_code(0)),
            aborted_reason: None,
            sandbox: None,
            spilled_path: Some(spill.clone()),
            spilled_bytes: 2048,
        };
        assert!(!apply_job_cancellation(
            &mut completed,
            true,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite
        ));
        assert_eq!(completed.text, "all tests passed");
        assert!(completed.aborted_reason.is_none());
        assert_eq!(completed.spilled_path.as_deref(), Some(spill.as_path()));
        assert_eq!(completed.spilled_bytes, 2048);
        assert_eq!(completed.raw_bytes, 2048);

        // 2. Active cancel with spilled_path: discard text and clear all spill/byte counters.
        let mut active = ShellOutcome {
            text: "partial noisy output".to_string(),
            raw_bytes: 4096,
            sent_bytes: 20,
            exit_status: None,
            aborted_reason: Some("Command aborted".to_string()),
            sandbox: None,
            spilled_path: Some(spill.clone()),
            spilled_bytes: 4096,
        };
        assert!(apply_job_cancellation(
            &mut active,
            true,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite
        ));
        assert_eq!(active.text, "(no output)");
        assert_eq!(active.raw_bytes, 0);
        assert_eq!(active.sent_bytes, 0);
        assert!(active.spilled_path.is_none());
        assert_eq!(active.spilled_bytes, 0);
        let active_res =
            finalize_shell_tool_result(active, mehh_sandbox::SandboxPolicy::WorkspaceWrite)
                .unwrap();
        let active_text = match &active_res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.as_str(),
            _ => panic!("expected text"),
        };
        assert_eq!(active_text, "Command aborted");
        assert!(!active_text.contains("Full output saved to"));
        assert!(active_res
            .details
            .as_ref()
            .and_then(|d| d.get("spilledPath"))
            .is_none());

        // 3. Active cancel on timeout preserves timeout reason rather than overwriting with "Command aborted".
        let mut timed_out = ShellOutcome {
            text: "partial".to_string(),
            raw_bytes: 7,
            sent_bytes: 7,
            exit_status: None,
            aborted_reason: Some("Command timed out after 500ms".to_string()),
            sandbox: None,
            spilled_path: Some(spill.clone()),
            spilled_bytes: 7,
        };
        assert!(apply_job_cancellation(
            &mut timed_out,
            true,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite
        ));
        assert_eq!(
            timed_out.aborted_reason.as_deref(),
            Some("Command timed out after 500ms")
        );
        assert!(timed_out.spilled_path.is_none());

        // 4. Sandbox denial diagnostic text is preserved so classify_violation still fires.
        let mut denied = ShellOutcome {
            text: "Read-only file system".to_string(),
            raw_bytes: 21,
            sent_bytes: 21,
            exit_status: Some(exit_status_for_code(1)),
            aborted_reason: Some("Command aborted".to_string()),
            sandbox: Some(ShellSandboxOutcome {
                policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
                network: mehh_sandbox::NetworkMode::Off,
                status: Some(mehh_sandbox::SandboxStatus::active("test")),
                blocked_network: Vec::new(),
                secrets_redacted: 0,
            }),
            spilled_path: None,
            spilled_bytes: 0,
        };
        assert!(apply_job_cancellation(
            &mut denied,
            true,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite
        ));
        assert_eq!(denied.text, "Read-only file system");
        let denied_res =
            finalize_shell_tool_result(denied, mehh_sandbox::SandboxPolicy::WorkspaceWrite)
                .unwrap();
        assert!(!denied_res.details.unwrap()["sandbox"]["violation"].is_null());

        // 5. Without exit_code or blocked_network, generic "permission denied" on a cancelled
        //    command is suppressed instead of emitting a spurious sandbox remediation hint.
        let mut noisy_cancel = ShellOutcome {
            text: "ls: /root: Permission denied".to_string(),
            raw_bytes: 28,
            sent_bytes: 28,
            exit_status: None,
            aborted_reason: Some("Command aborted".to_string()),
            sandbox: Some(ShellSandboxOutcome {
                policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
                network: mehh_sandbox::NetworkMode::Off,
                status: Some(mehh_sandbox::SandboxStatus::active("test")),
                blocked_network: Vec::new(),
                secrets_redacted: 0,
            }),
            spilled_path: Some(spill.clone()),
            spilled_bytes: 28,
        };
        assert!(apply_job_cancellation(
            &mut noisy_cancel,
            true,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite
        ));
        assert_eq!(noisy_cancel.text, "(no output)");
        assert_eq!(noisy_cancel.raw_bytes, 0);
        assert_eq!(noisy_cancel.sent_bytes, 0);
        assert!(noisy_cancel.spilled_path.is_none());
        assert_eq!(noisy_cancel.spilled_bytes, 0);
        let noisy_res =
            finalize_shell_tool_result(noisy_cancel, mehh_sandbox::SandboxPolicy::WorkspaceWrite)
                .unwrap();
        assert!(noisy_res.details.unwrap()["sandbox"]["violation"].is_null());

        // 6. Without exit_code, explicit wrapper markers and blocked_network are still preserved.
        let mut bwrap_cancel = ShellOutcome {
            text: "bwrap: Operation not permitted".to_string(),
            raw_bytes: 30,
            sent_bytes: 30,
            exit_status: None,
            aborted_reason: Some("Command aborted".to_string()),
            sandbox: Some(ShellSandboxOutcome {
                policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
                network: mehh_sandbox::NetworkMode::Off,
                status: Some(mehh_sandbox::SandboxStatus::active("test")),
                blocked_network: Vec::new(),
                secrets_redacted: 0,
            }),
            spilled_path: None,
            spilled_bytes: 0,
        };
        assert!(apply_job_cancellation(
            &mut bwrap_cancel,
            true,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite
        ));
        assert_eq!(bwrap_cancel.text, "bwrap: Operation not permitted");
        let bwrap_res =
            finalize_shell_tool_result(bwrap_cancel, mehh_sandbox::SandboxPolicy::WorkspaceWrite)
                .unwrap();
        assert!(!bwrap_res.details.unwrap()["sandbox"]["violation"].is_null());

        let mut net_cancel = ShellOutcome {
            text: "curl: failed".to_string(),
            raw_bytes: 12,
            sent_bytes: 12,
            exit_status: None,
            aborted_reason: Some("Command aborted".to_string()),
            sandbox: Some(ShellSandboxOutcome {
                policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
                network: mehh_sandbox::NetworkMode::Allowlist,
                status: Some(mehh_sandbox::SandboxStatus::active("test")),
                blocked_network: vec![mehh_sandbox::BlockedNetworkAttempt {
                    host: "blocked.example".to_string(),
                    port: 443,
                    reason: "not allowlisted".to_string(),
                    timestamp_ms: 1,
                }],
                secrets_redacted: 0,
            }),
            spilled_path: None,
            spilled_bytes: 0,
        };
        assert!(apply_job_cancellation(
            &mut net_cancel,
            true,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite
        ));
        assert_eq!(net_cancel.text, "curl: failed");

        // 7. DangerFullAccess suppresses cancelled output regardless of aborted_reason text.
        let mut full_access = ShellOutcome {
            text: "some output".to_string(),
            raw_bytes: 11,
            sent_bytes: 11,
            exit_status: None,
            aborted_reason: Some("sandbox denied".to_string()),
            sandbox: None,
            spilled_path: Some(spill.clone()),
            spilled_bytes: 11,
        };
        assert!(apply_job_cancellation(
            &mut full_access,
            true,
            mehh_sandbox::SandboxPolicy::DangerFullAccess
        ));
        assert_eq!(full_access.text, "(no output)");
        assert!(full_access.spilled_path.is_none());

        // 8. Under WorkspaceWrite without exit_status or markers, aborted_reason substrings alone
        //    do not preserve cancelled output.
        let mut reason_only = ShellOutcome {
            text: "partial output".to_string(),
            raw_bytes: 14,
            sent_bytes: 14,
            exit_status: None,
            aborted_reason: Some("sandbox denied".to_string()),
            sandbox: Some(ShellSandboxOutcome {
                policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
                network: mehh_sandbox::NetworkMode::Off,
                status: Some(mehh_sandbox::SandboxStatus::active("test")),
                blocked_network: Vec::new(),
                secrets_redacted: 0,
            }),
            spilled_path: Some(spill),
            spilled_bytes: 14,
        };
        assert!(apply_job_cancellation(
            &mut reason_only,
            true,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite
        ));
        assert_eq!(reason_only.text, "(no output)");
        assert!(reason_only.spilled_path.is_none());

        // 9. Without exit_status, high-confidence Windows Job Object limit markers are preserved.
        let mut job_limit_cancel = ShellOutcome {
            text: "STATUS_COMMITMENT_LIMIT (0xC000012D)".to_string(),
            raw_bytes: 36,
            sent_bytes: 36,
            exit_status: None,
            aborted_reason: Some("Command aborted".to_string()),
            sandbox: Some(ShellSandboxOutcome {
                policy: mehh_sandbox::SandboxPolicy::WorkspaceWrite,
                network: mehh_sandbox::NetworkMode::Off,
                status: Some(mehh_sandbox::SandboxStatus::active("test")),
                blocked_network: Vec::new(),
                secrets_redacted: 0,
            }),
            spilled_path: None,
            spilled_bytes: 0,
        };
        assert!(apply_job_cancellation(
            &mut job_limit_cancel,
            true,
            mehh_sandbox::SandboxPolicy::WorkspaceWrite
        ));
        assert_eq!(job_limit_cancel.text, "STATUS_COMMITMENT_LIMIT (0xC000012D)");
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
            spilled_path: None,
            spilled_bytes: 0,
        };
        let res = finalize_shell_tool_result(outcome, mehh_sandbox::SandboxPolicy::WorkspaceWrite)
            .expect("ok result");
        let details = res.details.expect("contextSavings details expected");
        assert_eq!(details["contextSavings"]["rawBytes"], 50_000);
        assert_eq!(details["contextSavings"]["sentBytes"], 17);
    }

    #[test]
    fn dc_spill_limits_capture_redacts_cross_chunk_and_boundary_secrets() {
        let half = MAX_STREAMING_PREVIEW_BYTES / 2;
        let cap_max = 1024;
        let mut cap = HeadTailCapture::with_spill_buffer(half, half, cap_max);
        let secret = "sk-ant-api03-12345678901234567890";
        // Split secret across two read chunks well before cap boundary
        cap.extend(b"HEADER line\nMIDDLE_TRACE here\n");
        cap.extend(b"token=sk-ant-api03-");
        cap.extend(b"12345678901234567890\n");
        // Pad up to cap so a second secret is cut right at the cap boundary
        let pad_len = cap_max.saturating_sub(cap.spill_buf.as_ref().unwrap().len() + 14);
        cap.extend(&vec![b'a'; pad_len]);
        cap.extend(b"\n");
        cap.extend(b"sk-ant-api03-CUT_OFF_TAIL_SECRET_1234567890");
        let text = cap.build_redacted_spill().expect("redacted spill payload");
        assert!(text.len() <= cap_max);
        assert!(text.contains("MIDDLE_TRACE"));
        assert!(!text.contains(secret), "cross-chunk secret leaked: {text}");
        assert!(
            !text.contains("sk-ant-api03-CUT"),
            "boundary-split secret prefix leaked: {text}"
        );

        let p = Path::new("/tmp/sessions/aaa/shell-1-00000000-0000-0000-0000-000000000001.log");
        let eager = format_shell_spill_footer(
            crate::session_spill::SpillAccessHint::EagerSessionSearch,
            p,
            128,
        )
        .unwrap();
        assert!(eager.contains("session_search") && eager.contains("search_spill"));
        let deferred = format_shell_spill_footer(
            crate::session_spill::SpillAccessHint::DeferredSessionSearch,
            p,
            128,
        )
        .unwrap();
        assert!(
            deferred.contains("call_deferred_tool")
                && deferred.contains("session_search")
                && deferred.contains("search_spill")
        );
        let direct = format_shell_spill_footer(
            crate::session_spill::SpillAccessHint::DirectPathOnly,
            p,
            128,
        )
        .unwrap();
        assert!(direct.contains("`read`"));
        assert!(format_shell_spill_footer(
            crate::session_spill::SpillAccessHint::Disabled,
            p,
            128
        )
        .is_none());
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

    #[test]
    fn shell_compact_mode_folds_cargo_compile_and_duplicate_chatter_while_preserving_errors_and_savings() {
        let raw = "\
   Compiling serde v1.0.0\n\
   Compiling tokio v1.40.0\n\
   Checking mehh-ai v0.1.0\n\
   Checking mehh-tools v0.1.0\n\
error[E0308]: mismatched types\n\
  --> src/lib.rs:10:5\n\
dup line\n\
dup line\n\
dup line\n\
dup line\n\
warning: unused variable\n\
test result: FAILED. 1 passed; 1 failed\n";
        let folded = fold_compact_shell_output(raw);
        assert!(folded.len() < raw.len(), "folded output must be smaller");
        assert!(folded.contains("error[E0308]: mismatched types"));
        assert!(folded.contains("warning: unused variable"));
        assert!(folded.contains("test result: FAILED"));
        assert!(folded.contains("omitted") || folded.contains("repeated"));

        let params = shell_tool_parameters("cmd");
        assert!(params["properties"].get("compact").is_some(), "compact parameter must exist");
    }

    #[test]
    fn readonly_micro_command_fast_path_handles_safe_commands_and_falls_back_on_metachars_or_protected_paths() {
        let dir = crate::TempTestDir::new("micro_fast_path");
        let ws = dir.path();
        std::fs::write(ws.join("hello.txt"), "line1\nline2\nline3\nline4\n").unwrap();
        std::fs::write(ws.join(".env"), "API_KEY=secret123\n").unwrap();
        let sb = std::sync::Arc::new(std::sync::RwLock::new(
            mehh_sandbox::SandboxConfig::default(),
        ));
        let policy = crate::core::context::PathPolicy::WorkspaceOnly(vec![ws.to_path_buf()]);

        let run_micro = |k, c: &str| {
            let tokens = tokenize_simple_micro_command(c)?;
            try_run_readonly_micro_command(k, ws, &policy, &sb, &tokens, None)
        };
        // Safe Bash commands succeed in-process.
        let pwd_out = run_micro(ShellKind::PosixSh, "pwd").expect("pwd handled");
        assert!(!pwd_out.text.trim().is_empty());
        assert!(pwd_out.sandbox.is_some());

        let wc_out = run_micro(ShellKind::PosixSh, "wc -l hello.txt").expect("wc -l handled");
        assert!(wc_out.text.contains("4"), "expected 4 lines: {}", wc_out.text);

        let head_out =
            run_micro(ShellKind::PosixSh, "head -n 2 hello.txt").expect("head handled");
        assert!(head_out.text.contains("line1") && head_out.text.contains("line2"));
        assert!(!head_out.text.contains("line3"));

        // Never intercept PowerShell.
        assert!(run_micro(ShellKind::WindowsPowerShell, "pwd").is_none());

        // Metacharacters / globs / vars / braces / comments fall back (None).
        for cmd in [
            "cat hello.txt | wc -l",
            "cat hello.txt > out.txt",
            "echo $HOME",
            "cat *.txt",
            "pwd && ls",
            "echo {a,b}",
            "echo hello # comment",
            "tail -n +2 hello.txt",
            "tail -n+2 hello.txt",
        ] {
            assert!(run_micro(ShellKind::PosixSh, cmd).is_none(), "must fall back on `{cmd}`");
        }

        // Missing cwd must fall back (None) even for non-file builtins.
        let missing_cwd = ws.join("does_not_exist");
        let pwd_toks = tokenize_simple_micro_command("pwd").unwrap();
        let echo_toks = tokenize_simple_micro_command("echo hi").unwrap();
        assert!(
            try_run_readonly_micro_command(
                ShellKind::PosixSh,
                &missing_cwd,
                &policy,
                &sb,
                &pwd_toks,
                None,
            )
            .is_none()
        );
        assert!(
            try_run_readonly_micro_command(
                ShellKind::PosixSh,
                &missing_cwd,
                &policy,
                &sb,
                &echo_toks,
                None,
            )
            .is_none()
        );

        // `cat ../outside.txt` under PathPolicy::Unrestricted must fall back (None).
        let outside_parent = crate::TempTestDir::new("micro_rel_parent");
        let sub_ws = outside_parent.path().join("ws");
        std::fs::create_dir_all(&sub_ws).unwrap();
        std::fs::write(outside_parent.path().join("outside.txt"), "secret\n").unwrap();
        let unrestricted = crate::core::context::PathPolicy::Unrestricted;
        let run_sub = |p: &crate::core::context::PathPolicy, c: &str| {
            let toks = tokenize_simple_micro_command(c)?;
            try_run_readonly_micro_command(ShellKind::PosixSh, &sub_ws, p, &sb, &toks, None)
        };
        assert!(
            run_sub(&unrestricted, "cat ../outside.txt").is_none(),
            "cat ../outside.txt must not read outside cwd in-process"
        );

        // Symlink escapes (to outside cwd and to .env) must fall back (None).
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                outside_parent.path().join("outside.txt"),
                sub_ws.join("link_out.txt"),
            )
            .unwrap();
            assert!(
                run_sub(&policy, "cat link_out.txt").is_none(),
                "symlink to outside cwd must fall back"
            );
            std::fs::write(sub_ws.join(".env"), "SECRET=1\n").unwrap();
            std::os::unix::fs::symlink(sub_ws.join(".env"), sub_ws.join("benign.txt")).unwrap();
            assert!(
                run_sub(&policy, "cat benign.txt").is_none(),
                "symlink to .env must fall back"
            );
        }
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_file(
                outside_parent.path().join("outside.txt"),
                sub_ws.join("link_out.txt"),
            )
            .is_ok()
            {
                assert!(
                    run_sub(&policy, "cat link_out.txt").is_none(),
                    "symlink to outside cwd must fall back"
                );
            }
            std::fs::write(sub_ws.join(".env"), "SECRET=1\n").unwrap();
            if std::os::windows::fs::symlink_file(
                sub_ws.join(".env"),
                sub_ws.join("benign.txt"),
            )
            .is_ok()
            {
                assert!(
                    run_sub(&policy, "cat benign.txt").is_none(),
                    "symlink to .env must fall back"
                );
            }
        }

        // Protected paths (.env) must not be read in-process (falls back with None).
        assert!(
            run_micro(ShellKind::PosixSh, "cat .env").is_none(),
            ".env must fall back to OS sandbox"
        );

        // Legitimate project file named settings.json under src/ succeeds in-process.
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src").join("settings.json"), "{\"ok\":true}\n").unwrap();
        let settings_out = run_micro(ShellKind::PosixSh, "cat src/settings.json")
            .expect("src/settings.json must be handled in-process");
        assert!(settings_out.text.contains("\"ok\":true"));

        // Out-of-workspace path falls back (None) even when PathPolicy::Unrestricted.
        let outside_dir = crate::TempTestDir::new("micro_outside");
        let outside_file = outside_dir.path().join("other.txt");
        std::fs::write(&outside_file, "outside\n").unwrap();
        let unrestricted = crate::core::context::PathPolicy::Unrestricted;
        let outside_tokens = vec![
            "cat".to_string(),
            outside_file.to_string_lossy().into_owned(),
        ];
        assert!(
            try_run_readonly_micro_command(
                ShellKind::PosixSh,
                ws,
                &unrestricted,
                &sb,
                &outside_tokens,
                None,
            )
            .is_none(),
            "out-of-workspace path must fall back to OS sandbox even with PathPolicy::Unrestricted"
        );

        // Large file > MAX_OUTPUT_CHARS is compressed/truncated via MAX_OUTPUT_CHARS.
        let big_body = "abcdef0123456789\n".repeat(4000);
        std::fs::write(ws.join("big.txt"), &big_body).unwrap();
        let big_out = run_micro(ShellKind::PosixSh, "cat big.txt").expect("big.txt handled");
        assert!(
            big_out.sent_bytes <= MAX_OUTPUT_CHARS + 512 && big_out.raw_bytes > big_out.sent_bytes,
            "large micro-command output must be bounded: raw={}, sent={}",
            big_out.raw_bytes,
            big_out.sent_bytes
        );
    }

    #[test]
    fn readonly_micro_command_cleans_output_and_handles_empty_and_false() {
        let dir = crate::TempTestDir::new("micro_clean_empty_false");
        let ws = dir.path();
        std::fs::write(ws.join("ansi.txt"), "\x1b[31mred\x1b[0m plain\n").unwrap();
        std::fs::write(ws.join("empty.txt"), "").unwrap();
        let sb = std::sync::Arc::new(std::sync::RwLock::new(
            mehh_sandbox::SandboxConfig::default(),
        ));
        let policy = crate::core::context::PathPolicy::WorkspaceOnly(vec![ws.to_path_buf()]);

        let run_micro = |c: &str| {
            let tokens = tokenize_simple_micro_command(c)?;
            try_run_readonly_micro_command(ShellKind::PosixSh, ws, &policy, &sb, &tokens, None)
        };
        let ansi_out = run_micro("cat ansi.txt").expect("ansi.txt handled");
        assert!(!ansi_out.text.contains('\x1b'), "ANSI escape must be cleaned: {:?}", ansi_out.text);
        assert!(ansi_out.text.contains("red plain"), "got: {}", ansi_out.text);

        let empty_out = run_micro("cat empty.txt").expect("empty.txt handled");
        assert_eq!(empty_out.text, "(no output)");

        let false_out = run_micro("false").expect("false handled");
        let status = false_out.exit_status.expect("false must carry exit status");
        assert!(!status.success());
        assert_eq!(status.code(), Some(1));

        // `false` finalizes like the subprocess path: error result whose
        // body names the exit code and whose details carry sandbox metadata.
        let res = finalize_shell_tool_result(false_out, mehh_sandbox::SandboxPolicy::WorkspaceWrite)
            .expect("false must finalize to an error result");
        assert_eq!(res.is_error, Some(true));
        let body = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => &t.text,
            _ => panic!("expected text content"),
        };
        assert!(body.contains("exited with code 1"), "unexpected body: {body}");
        assert!(
            res.details.as_ref().and_then(|d| d.get("sandbox")).is_some(),
            "details: {:?}",
            res.details
        );

        // DangerFullAccess micro outcomes coerce network to Full like the
        // subprocess outcome path.
        let sb_full = std::sync::Arc::new(std::sync::RwLock::new(
            mehh_sandbox::SandboxConfig {
                policy: mehh_sandbox::SandboxPolicy::DangerFullAccess,
                ..Default::default()
            },
        ));
        let echo_tokens = tokenize_simple_micro_command("echo hi").unwrap();
        let echo_out = try_run_readonly_micro_command(
            ShellKind::PosixSh,
            ws,
            &policy,
            &sb_full,
            &echo_tokens,
            None,
        )
        .expect("echo handled");
        assert_eq!(
            echo_out.sandbox.as_ref().expect("sandbox details").network,
            mehh_sandbox::NetworkMode::Full
        );
        assert_eq!(echo_out.raw_bytes, echo_out.sent_bytes);
    }

    #[test]
    fn readonly_micro_command_falls_back_for_protected_credential_files() {
        let dir = crate::TempTestDir::new("micro_protected_credentials");
        let ws = dir.path();
        for name in ["auth.json", "mcp-auth.json", "trust.json"] {
            std::fs::write(ws.join(name), "{\"secret\":true}\n").unwrap();
        }
        let sb = std::sync::Arc::new(std::sync::RwLock::new(
            mehh_sandbox::SandboxConfig::default(),
        ));
        let policy = crate::core::context::PathPolicy::WorkspaceOnly(vec![ws.to_path_buf()]);
        for name in ["auth.json", "mcp-auth.json", "trust.json"] {
            assert!(
                is_sensitive_micro_path(Path::new(name)),
                "{name} must be treated as a sensitive micro path"
            );
            let tokens = tokenize_simple_micro_command(&format!("cat {name}")).unwrap();
            assert!(
                try_run_readonly_micro_command(
                    ShellKind::PosixSh,
                    ws,
                    &policy,
                    &sb,
                    &tokens,
                    None,
                )
                .is_none(),
                "micro fast-path must not read protected credential file {name}"
            );
        }
    }

    #[test]
    fn head_tail_capture_separates_interleaved_stdout_stderr_for_redaction() {
        let mut cap = HeadTailCapture::with_spill_buffer(64, 64, 4096);
        let secret_part1 = b"OPENAI_API_KEY=sk-proj-1234567890";
        let secret_part2 = b"abcdefghijklmnopqrstuvwxyz123456\n";
        cap.extend_stream(false, secret_part1);
        cap.extend_stream(true, b"stderr-interleave-line\n");
        cap.extend_stream(false, secret_part2);
        let spilled = cap.build_redacted_spill().expect("spill output");
        assert!(
            !spilled.contains("sk-proj-1234567890abcdefghijklmnopqrstuvwxyz123456"),
            "interleaved stderr must not split stdout secret past redactor: {spilled}"
        );
        assert!(spilled.contains("stderr-interleave-line"));
    }
}
