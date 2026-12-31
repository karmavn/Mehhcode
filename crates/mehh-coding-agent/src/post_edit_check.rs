//! Adaptive batch-aware post-edit verification (Level 0 instant syntax checks +
//! Level 1 sandboxed toolchain checks with strict trust/mode/permission gating).

use std::path::{Path, PathBuf};

use mehh_agent::types::AfterToolCallContext;
use mehh_ai::{AssistantContentBlock, ToolResultContentBlock};
use mehh_sandbox::{NetworkMode, SandboxConfig, SandboxPolicy};
use tokio_util::sync::CancellationToken;

use crate::settings::HarnessProfile;
use crate::tool_inspection::{PermissionMode, ToolInspectionManager};

const MAX_VERIFY_OUTPUT_CHARS: usize = 1_500;
const MAX_LEVEL0_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Computes the effective timeout for a single Level 1 check.
/// Clamps the configured value to `[1_000, 60_000]` FIRST, then caps against
/// `child_remaining_ms` without lifting a short remaining budget back up to 1s.
pub fn effective_verify_timeout_ms(configured_ms: u64, child_remaining_ms: Option<u64>) -> u64 {
    let clamped = configured_ms.clamp(
        crate::settings::VERIFY_TIMEOUT_MIN_MS,
        crate::settings::VERIFY_TIMEOUT_MAX_MS,
    );
    match child_remaining_ms {
        Some(rem) => clamped.min(rem),
        None => clamped,
    }
}

/// Compact runtime flags controlling post-edit auto-verification across parent and subagents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoVerifyRuntime {
    pub trusted: bool,
    pub no_approve: bool,
    pub harness_profile: HarnessProfile,
    pub auto_verify: Option<bool>,
    pub l1_ceiling: crate::harness_policy::L1SubprocessCeiling,
    pub verify_timeouts: crate::settings::VerifyTimeouts,
}

/// Returns whether Level 1 toolchain verification is enabled by policy (`l1_ceiling` must
/// be `Allowed`, and `auto_verify` explicit setting or defaulting on only under `Guided`).
pub fn level1_enabled(rt: AutoVerifyRuntime) -> bool {
    rt.l1_ceiling == crate::harness_policy::L1SubprocessCeiling::Allowed
        && rt
            .auto_verify
            .unwrap_or(matches!(rt.harness_profile, HarnessProfile::Guided))
}

fn is_file_mutation_tool_call(
    tc: &mehh_ai::ToolCall,
    catalog: Option<&crate::tool_search::DeferredToolCatalog>,
) -> bool {
    if matches!(tc.name.as_str(), "write" | "edit" | "apply_patch") {
        return true;
    }
    if tc.name == "call_deferred_tool" {
        if tc.arguments_error.is_some() {
            return false;
        }
        if let Some(cat) = catalog {
            if let Ok(unwrapped) =
                crate::tool_search::unwrap_deferred_call_target(cat, &tc.arguments)
            {
                return matches!(
                    unwrapped.name.as_str(),
                    "write" | "edit" | "apply_patch"
                );
            }
        }
    }
    false
}

/// Returns `true` when `after_ctx` is the final file-mutation tool call
/// (`write`/`edit`/`apply_patch`, including validated deferred targets) emitted in
/// the current `AssistantMessage`.
pub fn is_last_file_mutation_in_batch(
    after_ctx: &AfterToolCallContext,
    catalog: Option<&crate::tool_search::DeferredToolCatalog>,
) -> bool {
    let last_id = after_ctx
        .assistant_message
        .content
        .iter()
        .rev()
        .find_map(|block| match block {
            AssistantContentBlock::ToolCall(tc) if is_file_mutation_tool_call(tc, catalog) => {
                Some(tc.id.as_str())
            }
            _ => None,
        });
    match last_id {
        Some(id) => id == after_ctx.tool_call.id,
        None => true,
    }
}

fn is_skipped_cargo_meta_file(path: &Path) -> bool {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if file_name.eq_ignore_ascii_case("build.rs") || file_name.eq_ignore_ascii_case("Cargo.toml") {
        return true;
    }
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(".cargo"))
    })
}

/// Evaluates whether Level 1 verification is permitted for `path` given trust, mode,
/// sandbox policy, batch position, and explicit `NeverAllow` rules.
#[allow(clippy::too_many_arguments)]
pub(crate) fn level1_precheck_allowed(
    rt: AutoVerifyRuntime,
    mode: PermissionMode,
    sandbox_policy: SandboxPolicy,
    path: &Path,
    is_last_in_batch: bool,
    is_error: bool,
    inspector: Option<&ToolInspectionManager>,
    cwd: &Path,
) -> bool {
    if is_error || !rt.trusted || rt.no_approve || !level1_enabled(rt) || !is_last_in_batch {
        return false;
    }
    if !matches!(mode, PermissionMode::SmartApprove | PermissionMode::Auto) {
        return false;
    }
    if sandbox_policy == SandboxPolicy::ReadOnly {
        return false;
    }
    if is_skipped_cargo_meta_file(path) {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => !inspector.is_some_and(|mgr| mgr.is_command_denied_by_rules("cargo check", cwd)),
        "py" => !inspector.is_some_and(|mgr| {
            mgr.is_command_denied_by_rules("python -I", cwd)
                && mgr.is_command_denied_by_rules("python3 -I", cwd)
        }),
        "ts" | "tsx" | "mts" | "cts" => !inspector.is_some_and(|mgr| {
            mgr.is_command_denied_by_rules("tsc --noEmit", cwd)
                || mgr.is_command_denied_by_rules("node", cwd)
        }),
        "go" => !inspector.is_some_and(|mgr| mgr.is_command_denied_by_rules("go vet", cwd)),
        _ => false,
    }
}

fn resolve_rel_or_abs(cwd: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn push_unique_path(out: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !out.contains(&candidate) {
        out.push(candidate);
    }
}

fn extract_current_paths(after_ctx: &AfterToolCallContext, cwd: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    match after_ctx.tool_call.name.as_str() {
        "write" | "edit" => {
            if let Some(p) = after_ctx.args.get("path").and_then(|v| v.as_str()) {
                push_unique_path(&mut paths, resolve_rel_or_abs(cwd, p));
            }
        }
        "apply_patch" => {
            if let Some(files) = after_ctx
                .result
                .details
                .as_ref()
                .and_then(|d| d.get("files"))
                .and_then(|v| v.as_array())
            {
                for item in files {
                    let op = item.get("op").and_then(|v| v.as_str()).unwrap_or("");
                    if op == "delete" {
                        continue;
                    }
                    if let Some(p) = item.get("path").and_then(|v| v.as_str()) {
                        push_unique_path(&mut paths, resolve_rel_or_abs(cwd, p));
                    }
                }
            }
        }
        _ => {}
    }
    paths
}

fn assistant_batch_key_for_message(
    assistant: &mehh_ai::AssistantMessage,
    catalog: Option<&crate::tool_search::DeferredToolCatalog>,
) -> (i64, Vec<String>) {
    let ids = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContentBlock::ToolCall(tc) if is_file_mutation_tool_call(tc, catalog) => {
                Some(tc.id.clone())
            }
            _ => None,
        })
        .collect();
    (assistant.timestamp, ids)
}

fn assistant_batch_key(
    after_ctx: &AfterToolCallContext,
    catalog: Option<&crate::tool_search::DeferredToolCatalog>,
) -> (i64, Vec<String>) {
    assistant_batch_key_for_message(&after_ctx.assistant_message, catalog)
}

/// Tracks succeeded file modifications within the current assistant tool-call batch
/// so Level 1 verification never inspects unexecuted/blocked calls and disables
/// `cargo check` for the whole batch whenever Cargo manifests or build scripts change.
#[derive(Default)]
pub(crate) struct TurnModifiedFiles {
    catalog: Option<std::sync::Arc<crate::tool_search::DeferredToolCatalog>>,
    turn_key: Option<(i64, Vec<String>)>,
    paths: Vec<PathBuf>,
    cargo_meta_touched: bool,
}

impl TurnModifiedFiles {
    pub(crate) fn with_catalog(
        catalog: Option<std::sync::Arc<crate::tool_search::DeferredToolCatalog>>,
    ) -> Self {
        Self {
            catalog,
            ..Self::default()
        }
    }

    pub(crate) fn record_succeeded(
        &mut self,
        after_ctx: &AfterToolCallContext,
        current_paths: &[PathBuf],
        finalize_batch: bool,
    ) -> (Vec<PathBuf>, bool) {
        let key = assistant_batch_key(after_ctx, self.catalog.as_deref());
        if self.turn_key.as_ref() != Some(&key) {
            self.turn_key = Some(key);
            self.paths.clear();
            self.cargo_meta_touched = false;
        }
        for path in current_paths {
            if is_skipped_cargo_meta_file(path) {
                self.cargo_meta_touched = true;
            }
            push_unique_path(&mut self.paths, path.clone());
        }
        let snapshot = (self.paths.clone(), self.cargo_meta_touched);
        if finalize_batch {
            self.paths.clear();
            self.cargo_meta_touched = false;
            self.turn_key = None;
        }
        snapshot
    }

    pub(crate) fn take_batch_on_last_error(
        &mut self,
        after_ctx: &AfterToolCallContext,
    ) -> (Vec<PathBuf>, bool) {
        self.take_pending_for_turn(&after_ctx.assistant_message)
    }

    /// Takes and clears the pending batch matching `assistant`'s batch key.
    /// Returns empty when the key does not match (leaving unrelated batches untouched).
    pub(crate) fn take_pending_for_turn(
        &mut self,
        assistant: &mehh_ai::AssistantMessage,
    ) -> (Vec<PathBuf>, bool) {
        let key = assistant_batch_key_for_message(assistant, self.catalog.as_deref());
        let matches_turn = match self.turn_key.as_ref() {
            Some(stored) => stored == &key || (stored.0 == key.0 && !self.paths.is_empty() && stored.1.iter().any(|id| assistant.content.iter().any(|b| matches!(b, AssistantContentBlock::ToolCall(tc) if &tc.id == id)))),
            None => false,
        };
        if !matches_turn {
            return (Vec::new(), false);
        }
        let snapshot = (std::mem::take(&mut self.paths), self.cargo_meta_touched);
        self.cargo_meta_touched = false;
        self.turn_key = None;
        snapshot
    }
}

fn check_rust_raw_string_start(bytes: &[u8], k: usize) -> Option<(usize, usize)> {
    if k > 0 && (bytes[k - 1].is_ascii_alphanumeric() || bytes[k - 1] == b'_') {
        return None;
    }
    let offset = match (bytes.get(k), bytes.get(k + 1)) {
        (Some(&b'r'), _) => 1,
        (Some(&(b'b' | b'c')), Some(&b'r')) => 2,
        _ => return None,
    };
    let mut hashes = 0usize;
    while bytes.get(k + offset + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if bytes.get(k + offset + hashes) == Some(&b'"') {
        Some((offset + hashes + 1, hashes))
    } else {
        None
    }
}

fn check_rust_char_literal_len(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'\'') {
        return None;
    }
    let window_start = start + 1;
    let window_end = window_start.saturating_add(64).min(bytes.len());
    let window = bytes.get(window_start..window_end)?;
    let rest = match std::str::from_utf8(window) {
        Ok(s) => s,
        Err(e) if e.valid_up_to() > 0 => std::str::from_utf8(&window[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    let mut it = rest.chars();
    let first = it.next()?;
    let second = it.next()?;
    if first != '\\' && second != '\'' {
        return None;
    }
    let mut escaped = first == '\\';
    for (char_offset, (rel_byte, ch)) in (2usize..).zip(rest.char_indices().skip(1)) {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '\'' {
            return Some(1 + rel_byte + ch.len_utf8());
        }
        if char_offset > 12 {
            return None;
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DelimiterLang {
    Rust,
    JsTs,
    Go,
    Cpp,
    Java,
    Generic,
}

fn check_cpp_raw_string_start(bytes: &[u8], k: usize) -> Option<(usize, usize, usize)> {
    if k > 0 && (bytes[k - 1].is_ascii_alphanumeric() || bytes[k - 1] == b'_') {
        return None;
    }
    let r_quote_len = if bytes.get(k..k + 4) == Some(b"u8R\"".as_slice()) {
        4
    } else if matches!(bytes.get(k), Some(b'u' | b'U' | b'L'))
        && bytes.get(k + 1..k + 3) == Some(b"R\"".as_slice())
    {
        3
    } else if bytes.get(k..k + 2) == Some(b"R\"".as_slice()) {
        2
    } else {
        return None;
    };
    let delim_start = k + r_quote_len;
    let mut delim_len = 0usize;
    while let Some(&ch) = bytes.get(delim_start + delim_len) {
        if ch == b'(' {
            return Some((r_quote_len + delim_len + 1, delim_start, delim_len));
        }
        if delim_len >= 16
            || ch.is_ascii_whitespace()
            || matches!(ch, b')' | b'\\' | b'\r' | b'\n')
            || ch.is_ascii_control()
        {
            return None;
        }
        delim_len += 1;
    }
    None
}

fn is_cpp_u8_char_prefix(bytes: &[u8], quote_idx: usize) -> bool {
    quote_idx >= 2
        && bytes[quote_idx - 2..quote_idx] == *b"u8"
        && (quote_idx == 2
            || !(bytes[quote_idx - 3].is_ascii_alphanumeric() || bytes[quote_idx - 3] == b'_'))
}

/// Instant (<5ms) bracket/delimiter balance checker respecting comments, strings,
/// Rust lifetimes/raw strings, JS/TS template literals/regexes, Go raw strings,
/// C++ raw strings/digit separators, and Java text blocks.
pub(crate) fn check_balanced_delimiters(source: &str, lang: DelimiterLang) -> Option<String> {
    #[derive(Clone, Copy)]
    enum State {
        Code,
        LineComment,
        BlockComment(usize),
        DoubleQuote { escaped: bool },
        SingleQuote { escaped: bool },
        RustRawString(usize),
        GoRawString,
        CppRawString { delim_start: usize, delim_len: usize },
        JavaTextBlock { escaped: bool },
        TemplateLiteral { escaped: bool },
        JsRegex { escaped: bool, in_class: bool },
    }

    let is_rust = lang == DelimiterLang::Rust;
    let is_js_ts = lang == DelimiterLang::JsTs;
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut state = State::Code;
    let mut regex_allowed = true;
    let mut stack: Vec<(char, usize)> = Vec::new();
    let mut template_expr_depths: Vec<usize> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();

        match state {
            State::LineComment => {
                if b == b'\n' {
                    line += 1;
                    state = State::Code;
                }
                i += 1;
            }
            State::BlockComment(mut depth) => {
                if b == b'\n' {
                    line += 1;
                    i += 1;
                } else if is_rust && b == b'/' && next == Some(b'*') {
                    depth += 1;
                    state = State::BlockComment(depth);
                    i += 2;
                } else if b == b'*' && next == Some(b'/') {
                    depth -= 1;
                    state = if depth == 0 {
                        State::Code
                    } else {
                        State::BlockComment(depth)
                    };
                    i += 2;
                } else {
                    i += 1;
                }
            }
            State::DoubleQuote { mut escaped } => {
                if b == b'\n' {
                    line += 1;
                }
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    state = State::Code;
                    regex_allowed = false;
                    i += 1;
                    continue;
                }
                state = State::DoubleQuote { escaped };
                i += 1;
            }
            State::SingleQuote { mut escaped } => {
                if b == b'\n' {
                    line += 1;
                }
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'\'' {
                    state = State::Code;
                    regex_allowed = false;
                    i += 1;
                    continue;
                }
                state = State::SingleQuote { escaped };
                i += 1;
            }
            State::RustRawString(hashes) => {
                if b == b'\n' {
                    line += 1;
                    i += 1;
                } else if b == b'"'
                    && (1..=hashes).all(|h| bytes.get(i + h) == Some(&b'#'))
                {
                    state = State::Code;
                    i += 1 + hashes;
                } else {
                    i += 1;
                }
            }
            State::GoRawString => {
                if b == b'\n' {
                    line += 1;
                } else if b == b'`' {
                    state = State::Code;
                }
                i += 1;
            }
            State::CppRawString {
                delim_start,
                delim_len,
            } => {
                if b == b'\n' {
                    line += 1;
                    i += 1;
                } else if b == b')'
                    && bytes.get(i + 1..i + 1 + delim_len)
                        == Some(&bytes[delim_start..delim_start + delim_len])
                    && bytes.get(i + 1 + delim_len) == Some(&b'"')
                {
                    state = State::Code;
                    i += 1 + delim_len + 1;
                } else {
                    i += 1;
                }
            }
            State::JavaTextBlock { mut escaped } => {
                if b == b'\n' {
                    line += 1;
                    escaped = false;
                    state = State::JavaTextBlock { escaped };
                    i += 1;
                } else if escaped {
                    escaped = false;
                    state = State::JavaTextBlock { escaped };
                    i += 1;
                } else if b == b'\\' {
                    state = State::JavaTextBlock { escaped: true };
                    i += 1;
                } else if bytes.get(i..i + 3) == Some(b"\"\"\"".as_slice()) {
                    state = State::Code;
                    i += 3;
                } else {
                    i += 1;
                }
            }
            State::TemplateLiteral { mut escaped } => {
                if b == b'\n' {
                    line += 1;
                }
                if escaped {
                    escaped = false;
                    state = State::TemplateLiteral { escaped };
                    i += 1;
                } else if b == b'\\' {
                    state = State::TemplateLiteral { escaped: true };
                    i += 1;
                } else if b == b'`' {
                    state = State::Code;
                    regex_allowed = false;
                    i += 1;
                } else if b == b'$' && next == Some(b'{') {
                    template_expr_depths.push(stack.len());
                    stack.push(('{', line));
                    state = State::Code;
                    regex_allowed = true;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            State::JsRegex {
                mut escaped,
                mut in_class,
            } => {
                if b == b'\n' {
                    // JS regex literals cannot span unescaped newlines; recover safely.
                    line += 1;
                    state = State::Code;
                    regex_allowed = true;
                    i += 1;
                    continue;
                }
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'[' {
                    in_class = true;
                } else if b == b']' && in_class {
                    in_class = false;
                } else if b == b'/' && !in_class {
                    state = State::Code;
                    regex_allowed = false;
                    i += 1;
                    continue;
                }
                state = State::JsRegex { escaped, in_class };
                i += 1;
            }
            State::Code => {
                if b == b'\n' {
                    line += 1;
                    i += 1;
                } else if b == b'/' && next == Some(b'/') {
                    state = State::LineComment;
                    i += 2;
                } else if b == b'/' && next == Some(b'*') {
                    state = State::BlockComment(1);
                    i += 2;
                } else if is_rust {
                    if let Some((prefix_len, hashes)) = check_rust_raw_string_start(bytes, i) {
                        state = State::RustRawString(hashes);
                        i += prefix_len;
                    } else if b == b'\'' {
                        if let Some(len) = check_rust_char_literal_len(bytes, i) {
                            i += len;
                        } else {
                            // Rust lifetime `'a` or `'static` -> consume just `'`
                            i += 1;
                        }
                    } else if b == b'"' {
                        state = State::DoubleQuote { escaped: false };
                        i += 1;
                    } else {
                        match b {
                            b'(' | b'[' | b'{' => stack.push((b as char, line)),
                            b')' | b']' | b'}' => {
                                let expected = match b {
                                    b')' => '(',
                                    b']' => '[',
                                    _ => '{',
                                };
                                match stack.pop() {
                                    Some((open, _)) if open == expected => {}
                                    Some((open, open_line)) => {
                                        return Some(format!(
                                            "Unbalanced delimiter: expected matching close for '{open}' (line {open_line}), found '{}' at line {line}",
                                            b as char
                                        ));
                                    }
                                    None => {
                                        return Some(format!(
                                            "Unexpected closing delimiter '{}' at line {line}",
                                            b as char
                                        ));
                                    }
                                }
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                } else if let Some((prefix_len, delim_start, delim_len)) =
                    (lang == DelimiterLang::Cpp)
                        .then(|| check_cpp_raw_string_start(bytes, i))
                        .flatten()
                {
                    state = State::CppRawString {
                        delim_start,
                        delim_len,
                    };
                    i += prefix_len;
                } else if lang == DelimiterLang::Cpp
                    && b == b'\''
                    && i > 0
                    && bytes[i - 1].is_ascii_hexdigit()
                    && next.is_some_and(|n| n.is_ascii_hexdigit())
                    && !is_cpp_u8_char_prefix(bytes, i)
                {
                    // C++14 numeric digit separator (e.g., 1'000'000 or 0xFF'FF).
                    i += 1;
                } else if lang == DelimiterLang::Java
                    && bytes.get(i..i + 3) == Some(b"\"\"\"".as_slice())
                {
                    state = State::JavaTextBlock { escaped: false };
                    i += 3;
                } else if lang == DelimiterLang::Go && b == b'`' {
                    state = State::GoRawString;
                    i += 1;
                } else if b == b'"' {
                    state = State::DoubleQuote { escaped: false };
                    i += 1;
                } else if b == b'\'' {
                    state = State::SingleQuote { escaped: false };
                    i += 1;
                } else if is_js_ts && b == b'`' {
                    state = State::TemplateLiteral { escaped: false };
                    i += 1;
                } else if is_js_ts && b == b'/' && regex_allowed {
                    state = State::JsRegex {
                        escaped: false,
                        in_class: false,
                    };
                    i += 1;
                } else if is_js_ts && !regex_allowed && (b == b'+' || b == b'-') && next == Some(b)
                {
                    // Postfix `++`/`--` yields a numeric value; a following `/` is division.
                    regex_allowed = false;
                    i += 2;
                } else {
                    match b {
                        b'(' | b'[' | b'{' => {
                            stack.push((b as char, line));
                            regex_allowed = true;
                        }
                        b')' | b']' | b'}' => {
                            let expected = match b {
                                b')' => '(',
                                b']' => '[',
                                _ => '{',
                            };
                            match stack.pop() {
                                Some((open, _)) if open == expected => {
                                    if b == b'}' && template_expr_depths.last() == Some(&stack.len())
                                    {
                                        template_expr_depths.pop();
                                        state = State::TemplateLiteral { escaped: false };
                                        regex_allowed = false;
                                    } else {
                                        regex_allowed = b == b'}';
                                    }
                                }
                                Some((open, open_line)) => {
                                    return Some(format!(
                                        "Unbalanced delimiter: expected matching close for '{open}' (line {open_line}), found '{}' at line {line}",
                                        b as char
                                    ));
                                }
                                None => {
                                    return Some(format!(
                                        "Unexpected closing delimiter '{}' at line {line}",
                                        b as char
                                    ));
                                }
                            }
                        }
                        b' ' | b'\t' | b'\r' => {}
                        b'=' | b',' | b';' | b':' | b'?' | b'!' | b'&' | b'|' | b'^' | b'~'
                        | b'<' | b'>' | b'+' | b'-' | b'*' | b'%' | b'/' => {
                            regex_allowed = true;
                        }
                        _ if is_js_ts && (b.is_ascii_alphabetic() || b == b'_') => {
                            // Check if this identifier is a keyword after which a regex literal can start.
                            let start = i;
                            while i < bytes.len()
                                && (bytes[i].is_ascii_alphanumeric()
                                    || bytes[i] == b'_'
                                    || bytes[i] == b'$')
                            {
                                i += 1;
                            }
                            let word = &source[start..i];
                            regex_allowed = matches!(
                                word,
                                "return"
                                    | "throw"
                                    | "case"
                                    | "in"
                                    | "of"
                                    | "typeof"
                                    | "void"
                                    | "delete"
                                    | "new"
                                    | "await"
                                    | "yield"
                                    | "else"
                                    | "do"
                            );
                            continue;
                        }
                        _ => {
                            regex_allowed = false;
                        }
                    }
                    i += 1;
                }
            }
        }
    }

    if let Some((open, open_line)) = stack.last() {
        return Some(format!(
            "Unclosed '{open}' opened at line {open_line}"
        ));
    }
    None
}

pub(crate) async fn check_level0_file(path: &Path, cwd: &Path) -> Option<String> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_json = ext == "json";
    let delimiter_lang = match ext.as_str() {
        "rs" => Some(DelimiterLang::Rust),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some(DelimiterLang::JsTs),
        "go" => Some(DelimiterLang::Go),
        "c" | "h" | "cpp" | "hpp" | "cc" => Some(DelimiterLang::Cpp),
        "java" => Some(DelimiterLang::Java),
        _ => None,
    };
    if !is_json && delimiter_lang.is_none() {
        return None;
    }

    let meta = tokio::fs::metadata(path).await.ok()?;
    if !meta.is_file() || meta.len() > MAX_LEVEL0_FILE_BYTES {
        return None;
    }
    let content = tokio::fs::read_to_string(path).await.ok()?;
    let rel = path
        .strip_prefix(cwd)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");

    if is_json {
        let json_text = mehh_ai::strip_utf8_bom(&content);
        if let Err(err) = serde_json::from_str::<serde_json::Value>(json_text) {
            return Some(format!("JSON syntax error in {rel}: {err}"));
        }
        return None;
    }

    let lang = delimiter_lang.unwrap_or(DelimiterLang::Generic);
    check_balanced_delimiters(&content, lang)
        .map(|msg| format!("Syntax balance check failed in {rel}: {msg}"))
}

async fn canonical_path_within_cwd(path: &Path, cwd: &Path) -> Option<PathBuf> {
    let canon_cwd = tokio::fs::canonicalize(cwd).await.ok()?;
    let canon_path = tokio::fs::canonicalize(path).await.ok()?;
    let norm_cwd = mehh_tools::core::context::normalize_path_for_comparison(&canon_cwd);
    let norm_path = mehh_tools::core::context::normalize_path_for_comparison(&canon_path);
    if !norm_path.starts_with(&norm_cwd) {
        return None;
    }
    let clean = crate::settings::strip_windows_verbatim_prefix(&canon_path.to_string_lossy())
        .into_owned();
    Some(PathBuf::from(clean))
}

async fn find_nearest_cargo_package(
    canon_file_in_cwd: &Path,
    cwd: &Path,
) -> Option<(PathBuf, Option<String>)> {
    let canon_cwd = tokio::fs::canonicalize(cwd).await.ok()?;
    let norm_cwd = mehh_tools::core::context::normalize_path_for_comparison(&canon_cwd);
    let mut dir = canon_file_in_cwd.parent();
    while let Some(d) = dir {
        let norm_d = mehh_tools::core::context::normalize_path_for_comparison(d);
        if !norm_d.starts_with(&norm_cwd) {
            break;
        }
        let manifest = d.join("Cargo.toml");
        if tokio::fs::metadata(&manifest)
            .await
            .is_ok_and(|m| m.is_file())
        {
            let content = tokio::fs::read_to_string(&manifest).await.ok()?;
            let pkg_name = parse_cargo_package_name(&content);
            let clean_dir =
                crate::settings::strip_windows_verbatim_prefix(&d.to_string_lossy())
                    .into_owned();
            return Some((PathBuf::from(clean_dir), pkg_name));
        }
        if norm_d == norm_cwd {
            break;
        }
        dir = d.parent();
    }
    None
}

fn parse_cargo_package_name(cargo_toml: &str) -> Option<String> {
    let mut in_package = false;
    for raw in cargo_toml.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_package = line.eq_ignore_ascii_case("[package]");
            continue;
        }
        if in_package {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "name" {
                    let trimmed = v.trim().trim_matches(|c| c == '"' || c == '\'');
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
        }
    }
    None
}

fn clip_verify_output(s: &str) -> String {
    let char_count = s.chars().count();
    if char_count <= MAX_VERIFY_OUTPUT_CHARS {
        return s.trim().to_string();
    }
    let clipped: String = s.chars().take(MAX_VERIFY_OUTPUT_CHARS).collect();
    format!("{}\n... [verification output truncated]", clipped.trim_end())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolchainCheckOutcome {
    Passed,
    Failed(String),
    TimedOut(u64),
    Cancelled,
    NotFound,
    Skipped,
    InfrastructureError(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L1Outcome {
    Passed,
    Failed,
    NotFound,
    Skipped,
    TimedOut,
    Cancelled,
    InfrastructureError,
}

impl L1Outcome {
    pub(crate) fn as_label(self) -> &'static str {
        match self {
            Self::Passed => "Passed",
            Self::Failed => "Failed",
            Self::NotFound => "NotFound",
            Self::Skipped => "Skipped",
            Self::TimedOut => "TimedOut",
            Self::Cancelled => "Cancelled",
            Self::InfrastructureError => "InfrastructureError",
        }
    }
}

fn is_level1_supported_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "rs" | "py" | "ts" | "tsx" | "mts" | "cts" | "go"
    ) || is_skipped_cargo_meta_file(path)
}

pub(crate) fn format_toolchain_outcome(
    label: &str,
    outcome: &ToolchainCheckOutcome,
) -> Option<String> {
    match outcome {
        ToolchainCheckOutcome::Passed
        | ToolchainCheckOutcome::NotFound
        | ToolchainCheckOutcome::Skipped => None,
        ToolchainCheckOutcome::Failed(msg) => {
            if msg.is_empty() || msg == "(no output)" {
                Some(format!("{label} failed (no output)"))
            } else {
                Some(format!("{label} failed:\n{msg}"))
            }
        }
        ToolchainCheckOutcome::TimedOut(ms) => {
            Some(format!("{label} unverified: timed out after {ms}ms"))
        }
        ToolchainCheckOutcome::Cancelled => Some(format!("{label} unverified: cancelled")),
        ToolchainCheckOutcome::InfrastructureError(err) => {
            Some(format!("{label} unverified: infrastructure error ({err})"))
        }
    }
}

/// True when `lower` contains `os error <code>` not followed by another
/// digit, so code 2 does not match errors 20-29 (and 13 does not match 130).
fn os_error_code_matches(lower: &str, code: u32) -> bool {
    let needle = format!("os error {code}");
    lower.match_indices(&needle).any(|(idx, _)| {
        lower[idx + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_digit())
    })
}

fn classify_shell_outcome(
    res: Result<mehh_tools::core::shell::ShellOutcome, String>,
    timeout_ms: u64,
    cancelled: bool,
) -> ToolchainCheckOutcome {
    if cancelled {
        return ToolchainCheckOutcome::Cancelled;
    }
    match res {
        Ok(outcome) => {
            if let Some(reason) = outcome.aborted_reason {
                let lower = reason.to_ascii_lowercase();
                if lower.contains("timed out") {
                    return ToolchainCheckOutcome::TimedOut(timeout_ms);
                }
                if lower.contains("abort") || lower.contains("cancel") {
                    return ToolchainCheckOutcome::Cancelled;
                }
                return ToolchainCheckOutcome::InfrastructureError(reason);
            }
            let Some(status) = outcome.exit_status else {
                return ToolchainCheckOutcome::InfrastructureError(
                    "missing exit status".to_string(),
                );
            };
            if status.success() {
                ToolchainCheckOutcome::Passed
            } else if status.code() == Some(127)
                || (outcome.text.contains("execvp")
                    && outcome.text.contains("No such file or directory"))
            {
                ToolchainCheckOutcome::NotFound
            } else {
                ToolchainCheckOutcome::Failed(clip_verify_output(&outcome.text))
            }
        }
        Err(err) => {
            let lower = err.to_ascii_lowercase();
            let is_non_missing_error = lower.contains("permission denied")
                || lower.contains("access is denied")
                || lower.contains("sandbox")
                || lower.contains("exec format")
                || lower.contains("argument list too long")
                || os_error_code_matches(&lower, 5)
                || os_error_code_matches(&lower, 13);
            let is_binary_missing = !is_non_missing_error
                && (lower.contains("program not found")
                    || lower.contains("command not found")
                    || lower.contains("no such file or directory")
                    || lower.contains("cannot find the file")
                    || os_error_code_matches(&lower, 2)
                    || os_error_code_matches(&lower, 3)
                    || (lower.contains("not found") && !lower.contains("cwd")));
            if is_binary_missing {
                ToolchainCheckOutcome::NotFound
            } else if lower.contains("timed out") {
                ToolchainCheckOutcome::TimedOut(timeout_ms)
            } else {
                ToolchainCheckOutcome::InfrastructureError(err)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_sandboxed_toolchain_check_with_env(
    program: &str,
    args: &[String],
    run_cwd: &Path,
    timeout_ms: u64,
    sandbox_cfg: &SandboxConfig,
    cancel: CancellationToken,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    extra_env: Vec<(String, String)>,
) -> ToolchainCheckOutcome {
    if cancel.is_cancelled() {
        return ToolchainCheckOutcome::Cancelled;
    }
    if timeout_ms == 0 {
        return ToolchainCheckOutcome::TimedOut(0);
    }
    let res = mehh_tools::core::shell::run_program_sandboxed_with_env(
        program,
        args,
        run_cwd,
        timeout_ms,
        cancel.clone(),
        Some(sandbox_cfg),
        proxy_pool,
        extra_env,
    )
    .await;
    classify_shell_outcome(res, timeout_ms, cancel.is_cancelled())
}

#[allow(clippy::too_many_arguments)]
async fn run_sandboxed_toolchain_check(
    program: &str,
    args: &[String],
    run_cwd: &Path,
    timeout_ms: u64,
    sandbox_cfg: &SandboxConfig,
    cancel: CancellationToken,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
) -> ToolchainCheckOutcome {
    run_sandboxed_toolchain_check_with_env(
        program,
        args,
        run_cwd,
        timeout_ms,
        sandbox_cfg,
        cancel,
        proxy_pool,
        Vec::new(),
    )
    .await
}

async fn find_nearest_file_within_cwd(
    canon_file_in_cwd: &Path,
    cwd: &Path,
    target_name: &str,
) -> Option<PathBuf> {
    let canon_cwd = tokio::fs::canonicalize(cwd).await.ok()?;
    let norm_cwd = mehh_tools::core::context::normalize_path_for_comparison(&canon_cwd);
    let mut dir = canon_file_in_cwd.parent();
    while let Some(d) = dir {
        let norm_d = mehh_tools::core::context::normalize_path_for_comparison(d);
        if !norm_d.starts_with(&norm_cwd) {
            break;
        }
        let candidate = d.join(target_name);
        if tokio::fs::metadata(&candidate)
            .await
            .is_ok_and(|m| m.is_file())
        {
            let clean_dir =
                crate::settings::strip_windows_verbatim_prefix(&d.to_string_lossy()).into_owned();
            return Some(PathBuf::from(clean_dir));
        }
        if norm_d == norm_cwd {
            break;
        }
        dir = d.parent();
    }
    None
}

async fn find_nearest_tsc_script(canon_file_in_cwd: &Path, cwd: &Path) -> Option<PathBuf> {
    let canon_cwd = tokio::fs::canonicalize(cwd).await.ok()?;
    let norm_cwd = mehh_tools::core::context::normalize_path_for_comparison(&canon_cwd);
    let mut dir = canon_file_in_cwd.parent();
    while let Some(d) = dir {
        let norm_d = mehh_tools::core::context::normalize_path_for_comparison(d);
        if !norm_d.starts_with(&norm_cwd) {
            break;
        }
        let candidate = d
            .join("node_modules")
            .join("typescript")
            .join("bin")
            .join("tsc");
        if tokio::fs::metadata(&candidate)
            .await
            .is_ok_and(|m| m.is_file())
        {
            let clean = crate::settings::strip_windows_verbatim_prefix(&candidate.to_string_lossy())
                .into_owned();
            return Some(PathBuf::from(clean));
        }
        if norm_d == norm_cwd {
            break;
        }
        dir = d.parent();
    }
    None
}

#[derive(Debug, Default, Clone)]
pub(crate) struct L1ScopeReport {
    pub(crate) passed: Vec<String>,
    pub(crate) failed: Vec<(Option<String>, String)>,
}

#[allow(clippy::too_many_arguments)]
async fn check_level1_batch_with_status(
    paths: &[PathBuf],
    cargo_meta_touched: bool,
    cwd: &Path,
    rt: AutoVerifyRuntime,
    mode: PermissionMode,
    sandbox_cfg: &SandboxConfig,
    is_last_in_batch: bool,
    inspector: Option<&ToolInspectionManager>,
    cancel: &CancellationToken,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    child_remaining_ms: Option<u64>,
) -> (Vec<String>, Option<bool>, Option<L1Outcome>, L1ScopeReport) {
    let mut scopes = L1ScopeReport::default();
    if cancel.is_cancelled() {
        return (Vec::new(), None, Some(L1Outcome::Cancelled), scopes);
    }
    let skip_all_cargo = cargo_meta_touched || paths.iter().any(|p| is_skipped_cargo_meta_file(p));
    let mut diagnostics = Vec::new();
    let mut saw_check = false;
    let mut all_passed = true;
    let mut saw_passed = false;
    let mut saw_failed = false;
    let mut saw_timed_out = false;
    let mut saw_cancelled = false;
    let mut saw_infra = false;
    let mut saw_not_found = false;
    let mut saw_skipped = skip_all_cargo
        && paths
            .iter()
            .any(|p| is_skipped_cargo_meta_file(p) || p.extension().is_some_and(|e| e == "rs"));
    let mut record_outcome = |outcome: &ToolchainCheckOutcome| {
        match outcome {
            ToolchainCheckOutcome::Passed => saw_passed = true,
            ToolchainCheckOutcome::Failed(_) => saw_failed = true,
            ToolchainCheckOutcome::TimedOut(_) => saw_timed_out = true,
            ToolchainCheckOutcome::Cancelled => saw_cancelled = true,
            ToolchainCheckOutcome::NotFound => saw_not_found = true,
            ToolchainCheckOutcome::Skipped => saw_skipped = true,
            ToolchainCheckOutcome::InfrastructureError(_) => saw_infra = true,
        }
        if !matches!(outcome, ToolchainCheckOutcome::Skipped | ToolchainCheckOutcome::NotFound) {
            saw_check = true;
            if !matches!(outcome, ToolchainCheckOutcome::Passed) {
                all_passed = false;
            }
        }
    };
    let mut checked_cargo_pkgs: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut checked_py: Vec<PathBuf> = Vec::new();
    let mut checked_ts: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut checked_go: Vec<(PathBuf, String)> = Vec::new();

    for path in paths {
        if cancel.is_cancelled() {
            return (diagnostics, None, Some(L1Outcome::Cancelled), scopes);
        }
        let Some(canon_path) = canonical_path_within_cwd(path, cwd).await else {
            continue;
        };
        if !level1_precheck_allowed(
            rt,
            mode,
            sandbox_cfg.policy,
            &canon_path,
            is_last_in_batch,
            false,
            inspector,
            cwd,
        ) {
            continue;
        }
        let ext = canon_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "rs" {
            if skip_all_cargo {
                continue;
            }
            if let Some(pkg) = find_nearest_cargo_package(&canon_path, cwd).await {
                if !checked_cargo_pkgs.contains(&pkg) {
                    checked_cargo_pkgs.push(pkg);
                }
            }
        } else if ext == "py" && !checked_py.contains(&canon_path) {
            checked_py.push(canon_path);
        } else if matches!(ext.as_str(), "ts" | "tsx" | "mts" | "cts") {
            if let (Some(tsconfig_dir), Some(tsc_script)) = (
                find_nearest_file_within_cwd(&canon_path, cwd, "tsconfig.json").await,
                find_nearest_tsc_script(&canon_path, cwd).await,
            ) {
                let pair = (tsconfig_dir, tsc_script);
                if !checked_ts.contains(&pair) {
                    checked_ts.push(pair);
                }
            }
        } else if ext == "go" {
            if let Some(go_mod_dir) = find_nearest_file_within_cwd(&canon_path, cwd, "go.mod").await
            {
                let pkg_arg = canon_path
                    .parent()
                    .and_then(|p| p.strip_prefix(&go_mod_dir).ok())
                    .map(|rel| {
                        let s = rel.to_string_lossy().replace('\\', "/");
                        if s.is_empty() {
                            ".".to_string()
                        } else {
                            format!("./{s}")
                        }
                    })
                    .unwrap_or_else(|| ".".to_string());
                let pair = (go_mod_dir, pkg_arg);
                if !checked_go.contains(&pair) {
                    checked_go.push(pair);
                }
            }
        }
    }

    let batch_deadline = child_remaining_ms
        .map(|rem| tokio::time::Instant::now() + std::time::Duration::from_millis(rem));
    let budget_exhausted = || {
        batch_deadline.is_some_and(|dl| dl <= tokio::time::Instant::now())
    };
    let mut noted_deadline = false;
    let mut note_deadline = |diagnostics: &mut Vec<String>, scopes: &mut L1ScopeReport| {
        if !noted_deadline {
            noted_deadline = true;
            let msg = "unverified: child verification deadline exhausted".to_string();
            scopes.failed.push((None, msg.clone()));
            diagnostics.push(msg);
        }
    };
    let next_timeout = |configured_ms: u64| -> u64 {
        let rem = batch_deadline
            .map(|dl| dl.saturating_duration_since(tokio::time::Instant::now()).as_millis() as u64);
        effective_verify_timeout_ms(configured_ms, rem)
    };

    for (manifest_dir, pkg_name) in checked_cargo_pkgs {
        if cancel.is_cancelled() {
            break;
        }
        if budget_exhausted() {
            note_deadline(&mut diagnostics, &mut scopes);
            break;
        }
        let rust_timeout = next_timeout(rt.verify_timeouts.rust_ms());
        if rust_timeout == 0 {
            note_deadline(&mut diagnostics, &mut scopes);
            break;
        }
        let mut args = vec!["check".to_string()];
        if let Some(ref pkg) = pkg_name {
            args.push("-p".to_string());
            args.push(pkg.clone());
        }
        args.push("--message-format=short".to_string());
        args.push("--quiet".to_string());
        if sandbox_cfg.network == NetworkMode::Off {
            args.push("--offline".to_string());
        }
        let outcome = run_sandboxed_toolchain_check(
            "cargo",
            &args,
            &manifest_dir,
            rust_timeout,
            sandbox_cfg,
            cancel.clone(),
            proxy_pool,
        )
        .await;
        record_outcome(&outcome);
        let scope = format!(
            "cargo:{}:{}",
            manifest_dir.display(),
            pkg_name.as_deref().unwrap_or("*")
        );
        if matches!(outcome, ToolchainCheckOutcome::Passed) {
            scopes.passed.push(scope.clone());
        }
        if let Some(note) = format_toolchain_outcome("cargo check", &outcome) {
            scopes.failed.push((Some(scope), note.clone()));
            diagnostics.push(note);
        }
    }

    let python_denied =
        inspector.is_some_and(|mgr| mgr.is_command_denied_by_rules("python -I", cwd));
    let python3_denied =
        inspector.is_some_and(|mgr| mgr.is_command_denied_by_rules("python3 -I", cwd));
    for py_path in checked_py {
        if cancel.is_cancelled() {
            break;
        }
        if budget_exhausted() {
            note_deadline(&mut diagnostics, &mut scopes);
            break;
        }
        let file_str = py_path.to_string_lossy().into_owned();
        let args = vec![
            "-I".to_string(),
            "-B".to_string(),
            "-c".to_string(),
            "import ast, sys; ast.parse(open(sys.argv[1], 'rb').read(), sys.argv[1])".to_string(),
            file_str,
        ];
        let mut outcome = if !python_denied {
            let py_timeout = next_timeout(rt.verify_timeouts.python_ms());
            if py_timeout == 0 {
                note_deadline(&mut diagnostics, &mut scopes);
                break;
            }
            run_sandboxed_toolchain_check(
                "python",
                &args,
                cwd,
                py_timeout,
                sandbox_cfg,
                cancel.clone(),
                proxy_pool,
            )
            .await
        } else {
            ToolchainCheckOutcome::NotFound
        };
        if matches!(outcome, ToolchainCheckOutcome::NotFound) && !python3_denied {
            let py_timeout = next_timeout(rt.verify_timeouts.python_ms());
            if py_timeout == 0 {
                note_deadline(&mut diagnostics, &mut scopes);
                break;
            }
            outcome = run_sandboxed_toolchain_check(
                "python3",
                &args,
                cwd,
                py_timeout,
                sandbox_cfg,
                cancel.clone(),
                proxy_pool,
            )
            .await;
        }
        record_outcome(&outcome);
        let scope = format!("py:{}", py_path.display());
        if matches!(outcome, ToolchainCheckOutcome::Passed) {
            scopes.passed.push(scope.clone());
        }
        if let Some(note) = format_toolchain_outcome("python ast check", &outcome) {
            scopes.failed.push((Some(scope), note.clone()));
            diagnostics.push(note);
        }
    }

    for (tsconfig_dir, tsc_script) in checked_ts {
        if cancel.is_cancelled() {
            break;
        }
        if budget_exhausted() {
            note_deadline(&mut diagnostics, &mut scopes);
            break;
        }
        let ts_timeout = next_timeout(rt.verify_timeouts.ts_ms());
        if ts_timeout == 0 {
            note_deadline(&mut diagnostics, &mut scopes);
            break;
        }
        let args = vec![
            tsc_script.to_string_lossy().into_owned(),
            "--noEmit".to_string(),
            "--pretty".to_string(),
            "false".to_string(),
        ];
        let outcome = run_sandboxed_toolchain_check(
            "node",
            &args,
            &tsconfig_dir,
            ts_timeout,
            sandbox_cfg,
            cancel.clone(),
            proxy_pool,
        )
        .await;
        record_outcome(&outcome);
        let scope = format!("ts:{}", tsconfig_dir.display());
        if matches!(outcome, ToolchainCheckOutcome::Passed) {
            scopes.passed.push(scope.clone());
        }
        if let Some(note) = format_toolchain_outcome("tsc --noEmit", &outcome) {
            scopes.failed.push((Some(scope), note.clone()));
            diagnostics.push(note);
        }
    }

    for (go_mod_dir, pkg_arg) in checked_go {
        if cancel.is_cancelled() {
            break;
        }
        if budget_exhausted() {
            note_deadline(&mut diagnostics, &mut scopes);
            break;
        }
        let go_timeout = next_timeout(rt.verify_timeouts.go_ms());
        if go_timeout == 0 {
            note_deadline(&mut diagnostics, &mut scopes);
            break;
        }
        let temp_gocache =
            std::env::temp_dir().join(format!("mehh-gocache-{}", uuid::Uuid::now_v7()));
        if let Err(err) = tokio::fs::create_dir_all(&temp_gocache).await {
            let outcome = ToolchainCheckOutcome::InfrastructureError(format!(
                "failed creating temp GOCACHE: {err}"
            ));
            record_outcome(&outcome);
            let scope = format!("go:{}:{pkg_arg}", go_mod_dir.display());
            if let Some(note) = format_toolchain_outcome("go vet", &outcome) {
                scopes.failed.push((Some(scope), note.clone()));
                diagnostics.push(note);
            }
            continue;
        }
        let scope = format!("go:{}:{pkg_arg}", go_mod_dir.display());
        let args = vec!["vet".to_string(), pkg_arg];
        let extra_env = vec![
            ("GOPROXY".to_string(), "off".to_string()),
            ("GOTOOLCHAIN".to_string(), "local".to_string()),
            (
                "GOCACHE".to_string(),
                temp_gocache.to_string_lossy().into_owned(),
            ),
        ];
        let mut go_sandbox = sandbox_cfg.clone();
        go_sandbox.extra_writable_roots.push(temp_gocache.clone());
        let outcome = run_sandboxed_toolchain_check_with_env(
            "go",
            &args,
            &go_mod_dir,
            go_timeout,
            &go_sandbox,
            cancel.clone(),
            proxy_pool,
            extra_env,
        )
        .await;
        let _ = tokio::fs::remove_dir_all(&temp_gocache).await;
        record_outcome(&outcome);
        if matches!(outcome, ToolchainCheckOutcome::Passed) {
            scopes.passed.push(scope.clone());
        }
        if let Some(note) = format_toolchain_outcome("go vet", &outcome) {
            scopes.failed.push((Some(scope), note.clone()));
            diagnostics.push(note);
        }
    }

    let l1_passed = if saw_check && !all_passed {
        Some(false)
    } else if saw_check && !cancel.is_cancelled() && !noted_deadline {
        Some(true)
    } else {
        None
    };
    let l1_outcome = if saw_failed {
        Some(L1Outcome::Failed)
    } else if saw_timed_out {
        Some(L1Outcome::TimedOut)
    } else if saw_cancelled || cancel.is_cancelled() {
        Some(L1Outcome::Cancelled)
    } else if saw_infra {
        Some(L1Outcome::InfrastructureError)
    } else if noted_deadline {
        Some(L1Outcome::TimedOut)
    } else if saw_passed {
        Some(L1Outcome::Passed)
    } else if saw_not_found {
        Some(L1Outcome::NotFound)
    } else if saw_skipped || paths.iter().any(|p| is_level1_supported_path(p)) {
        Some(L1Outcome::Skipped)
    } else {
        None
    };
    (diagnostics, l1_passed, l1_outcome, scopes)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn check_level1_batch(
    paths: &[PathBuf],
    cargo_meta_touched: bool,
    cwd: &Path,
    rt: AutoVerifyRuntime,
    mode: PermissionMode,
    sandbox_cfg: &SandboxConfig,
    is_last_in_batch: bool,
    inspector: Option<&ToolInspectionManager>,
    cancel: &CancellationToken,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    child_remaining_ms: Option<u64>,
) -> (Vec<String>, Option<bool>) {
    let (diagnostics, l1_passed, _, _) = check_level1_batch_with_status(
        paths,
        cargo_meta_touched,
        cwd,
        rt,
        mode,
        sandbox_cfg,
        is_last_in_batch,
        inspector,
        cancel,
        proxy_pool,
        child_remaining_ms,
    )
    .await;
    (diagnostics, l1_passed)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn flush_pending_level1_with_status(
    assistant: &mehh_ai::AssistantMessage,
    cwd: &Path,
    rt: AutoVerifyRuntime,
    sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    inspector: Option<&ToolInspectionManager>,
    turn_modified: &std::sync::Mutex<TurnModifiedFiles>,
    cancel: &CancellationToken,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    child_remaining_ms: Option<u64>,
) -> (Option<String>, Option<bool>, Option<L1Outcome>, L1ScopeReport) {
    let (batch_paths, cargo_meta_touched) =
        mehh_ai::lock_recover(turn_modified).take_pending_for_turn(assistant);
    if batch_paths.is_empty() {
        return (None, None, None, L1ScopeReport::default());
    }
    if cancel.is_cancelled() {
        return (None, None, Some(L1Outcome::Cancelled), L1ScopeReport::default());
    }
    if !level1_enabled(rt) || !rt.trusted || rt.no_approve {
        let skipped = batch_paths
            .iter()
            .any(|p| is_level1_supported_path(p))
            .then_some(L1Outcome::Skipped);
        return (None, None, skipped, L1ScopeReport::default());
    }
    let Some(insp) = inspector else {
        return (None, None, None, L1ScopeReport::default());
    };
    let mode = insp.current_permission_mode();
    let sb_cfg = sandbox_config
        .map(|sb| mehh_ai::read_recover(sb).clone())
        .unwrap_or_default();
    let (l1_notes, l1_passed, l1_outcome, scopes) = check_level1_batch_with_status(
        &batch_paths,
        cargo_meta_touched,
        cwd,
        rt,
        mode,
        &sb_cfg,
        true,
        Some(insp),
        cancel,
        proxy_pool,
        child_remaining_ms,
    )
    .await;
    (
        (!l1_notes.is_empty()).then(|| l1_notes.join("\n")),
        l1_passed,
        l1_outcome,
        scopes,
    )
}

/// Flushes any pending succeeded mutations for `assistant` at `finish_turn` when an
/// earlier mutation succeeded and a later mutation failed validation or was blocked before
/// `after_tool_call`. Takes and clears under lock before awaiting.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn flush_pending_level1(
    assistant: &mehh_ai::AssistantMessage,
    cwd: &Path,
    rt: AutoVerifyRuntime,
    sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    inspector: Option<&ToolInspectionManager>,
    turn_modified: &std::sync::Mutex<TurnModifiedFiles>,
    cancel: &CancellationToken,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    child_remaining_ms: Option<u64>,
) -> (Option<String>, Option<bool>) {
    let (note, passed, _, _) = flush_pending_level1_with_status(
        assistant,
        cwd,
        rt,
        sandbox_config,
        inspector,
        turn_modified,
        cancel,
        proxy_pool,
        child_remaining_ms,
    )
    .await;
    (note, passed)
}

/// Runs Level 0 syntax checks on the current file-mutation tool call and (when gated)
/// Level 1 sandboxed toolchain checks on the completed batch.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn verify_modified_files_with_status(
    after_ctx: &AfterToolCallContext,
    cwd: &Path,
    rt: AutoVerifyRuntime,
    sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    inspector: Option<&ToolInspectionManager>,
    turn_modified: &std::sync::Mutex<TurnModifiedFiles>,
    cancel: CancellationToken,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    catalog: Option<&crate::tool_search::DeferredToolCatalog>,
    child_remaining_ms: Option<u64>,
) -> (Option<String>, Option<bool>, Option<L1Outcome>, L1ScopeReport) {
    if !matches!(
        after_ctx.tool_call.name.as_str(),
        "write" | "edit" | "apply_patch"
    ) {
        return (None, None, None, L1ScopeReport::default());
    }

    let is_last = is_last_file_mutation_in_batch(after_ctx, catalog);
    if after_ctx.is_error {
        if !is_last {
            return (None, None, None, L1ScopeReport::default());
        }
        let (batch_paths, cargo_meta_touched) =
            mehh_ai::lock_recover(turn_modified).take_batch_on_last_error(after_ctx);
        if batch_paths.is_empty() {
            return (None, None, None, L1ScopeReport::default());
        }
        let mut notes = Vec::new();
        let mut l1_outcome = None;
        if let Some(insp) = inspector {
            let mode = insp.current_permission_mode();
            let sb_cfg = sandbox_config
                .map(|sb| mehh_ai::read_recover(sb).clone())
                .unwrap_or_default();
            if cancel.is_cancelled() {
                l1_outcome = Some(L1Outcome::Cancelled);
            } else if level1_enabled(rt) && rt.trusted && !rt.no_approve {
                let (l1_notes, l1_passed, status, scopes) = check_level1_batch_with_status(
                    &batch_paths,
                    cargo_meta_touched,
                    cwd,
                    rt,
                    mode,
                    &sb_cfg,
                    true,
                    Some(insp),
                    &cancel,
                    proxy_pool,
                    child_remaining_ms,
                )
                .await;
                notes.extend(l1_notes);
                return (
                    (!notes.is_empty()).then(|| notes.join("\n")),
                    l1_passed,
                    status,
                    scopes,
                );
            } else if batch_paths.iter().any(|p| is_level1_supported_path(p)) {
                l1_outcome = Some(L1Outcome::Skipped);
            }
        }
        return (
            (!notes.is_empty()).then(|| notes.join("\n")),
            None,
            l1_outcome,
            L1ScopeReport::default(),
        );
    }

    let current_paths = extract_current_paths(after_ctx, cwd);
    let (batch_paths, cargo_meta_touched) =
        mehh_ai::lock_recover(turn_modified).record_succeeded(after_ctx, &current_paths, is_last);
    if current_paths.is_empty() && (!is_last || batch_paths.is_empty()) {
        return (None, None, None, L1ScopeReport::default());
    }

    let mut notes = Vec::new();
    for path in &current_paths {
        if let Some(err) = check_level0_file(path, cwd).await {
            notes.push(err);
        }
    }

    let mut l1_passed = None;
    let mut l1_outcome = None;
    let mut l1_scopes = L1ScopeReport::default();
    if !batch_paths.is_empty() {
        if let Some(insp) = inspector {
            let mode = insp.current_permission_mode();
            let sb_cfg = sandbox_config
                .map(|sb| mehh_ai::read_recover(sb).clone())
                .unwrap_or_default();
            if is_last {
                if cancel.is_cancelled() {
                    l1_outcome = Some(L1Outcome::Cancelled);
                } else if level1_enabled(rt) && rt.trusted && !rt.no_approve {
                    let (l1_notes, passed, status, scopes) = check_level1_batch_with_status(
                        &batch_paths,
                        cargo_meta_touched,
                        cwd,
                        rt,
                        mode,
                        &sb_cfg,
                        is_last,
                        Some(insp),
                        &cancel,
                        proxy_pool,
                        child_remaining_ms,
                    )
                    .await;
                    l1_passed = passed;
                    l1_outcome = status;
                    l1_scopes = scopes;
                    notes.extend(l1_notes);
                } else if batch_paths.iter().any(|p| is_level1_supported_path(p)) {
                    l1_outcome = Some(L1Outcome::Skipped);
                }
            }
        }
    }

    (
        (!notes.is_empty()).then(|| notes.join("\n")),
        l1_passed,
        l1_outcome,
        l1_scopes,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn verify_modified_files_with_outcome(
    after_ctx: &AfterToolCallContext,
    cwd: &Path,
    rt: AutoVerifyRuntime,
    sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    inspector: Option<&ToolInspectionManager>,
    turn_modified: &std::sync::Mutex<TurnModifiedFiles>,
    cancel: CancellationToken,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    catalog: Option<&crate::tool_search::DeferredToolCatalog>,
    child_remaining_ms: Option<u64>,
) -> (Option<String>, Option<bool>) {
    let (note, l1_passed, _, _) = verify_modified_files_with_status(
        after_ctx,
        cwd,
        rt,
        sandbox_config,
        inspector,
        turn_modified,
        cancel,
        proxy_pool,
        catalog,
        child_remaining_ms,
    )
    .await;
    (note, l1_passed)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn verify_modified_files(
    after_ctx: &AfterToolCallContext,
    cwd: &Path,
    rt: AutoVerifyRuntime,
    sandbox_config: Option<&mehh_tools::SharedSandboxConfig>,
    inspector: Option<&ToolInspectionManager>,
    turn_modified: &std::sync::Mutex<TurnModifiedFiles>,
    cancel: CancellationToken,
    proxy_pool: Option<&std::sync::Arc<mehh_sandbox::ProxyPool>>,
    catalog: Option<&crate::tool_search::DeferredToolCatalog>,
    child_remaining_ms: Option<u64>,
) -> Option<String> {
    verify_modified_files_with_outcome(
        after_ctx,
        cwd,
        rt,
        sandbox_config,
        inspector,
        turn_modified,
        cancel,
        proxy_pool,
        catalog,
        child_remaining_ms,
    )
    .await
    .0
}

/// Appends `[auto-verify]` diagnostics onto a tool result content block list before redaction/audit.
pub(crate) fn append_verification_note_to_content(
    content: &mut Vec<ToolResultContentBlock>,
    note: &str,
) {
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return;
    }
    let formatted = format!("[auto-verify]\n{trimmed}");
    if let Some(ToolResultContentBlock::Text(last_text)) = content.last_mut() {
        if !last_text.text.is_empty() {
            last_text.text.push_str("\n\n");
        }
        last_text.text.push_str(&formatted);
    } else {
        content.push(ToolResultContentBlock::Text(mehh_ai::TextContent {
            text: formatted,
            text_signature: None,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_agent::types::AgentContext;
    use mehh_ai::ToolCall;
    use std::sync::Arc;

    #[test]
    fn dc_gate_dirty() {
        use crate::verification_state::VerificationState;
        let mut state = VerificationState::default();
        let mut turn = mehh_agent::types::AgentTurnContext {
            turn_index: 1,
            messages: Arc::new(vec![]),
            assistant_message: mehh_ai::faux_assistant_message("done"),
            tool_results: vec![],
        };
        for path in ["README.md", "fixtures/sample.json", "docs/example.rs"] {
            state.observe(&make_after_ctx(vec![("1", "write", path)], 0, false));
            assert!(state.finish(&turn, 1).is_none());
        }
        let edit = make_after_ctx(vec![("1", "edit", "src/lib.rs")], 0, false);
        state.observe(&edit);
        let mut shell = make_after_ctx(vec![("2", "bash", "")], 0, false);
        shell.args.insert("command".into(), "cargo test | tail".into());
        state.observe(&shell);
        shell.args.insert("command".into(), "cargo test".into());
        shell.is_error = true;
        state.observe(&shell);
        turn.assistant_message.stop_reason = mehh_ai::StopReason::Error;
        assert!(state.finish(&turn, 1).is_none());
        turn.assistant_message.stop_reason = mehh_ai::StopReason::Stop;
        // L1 passing records typed outcome without clearing dirty; a newer edit clears stale L1 status.
        state.record_l1_outcome(Some(true));
        assert_eq!(state.l1_passed, Some(true));
        state.observe(&edit);
        assert_eq!(state.l1_passed, None);
        state.record_l1_outcome(Some(true));
        assert_eq!(state.l1_passed, Some(true));
        let first = state.finish(&turn, 1).unwrap();
        assert!(first.inject_message.is_some());
        // If the gate was dropped before provider delivery, nudged is NOT committed.
        let retry = state.finish(&turn, 1).unwrap();
        retry
            .inject_consumed
            .as_ref()
            .unwrap()
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(state.finish(&turn, 1).is_none());
        let mut state = VerificationState::default();
        state.observe(&edit);
        shell.is_error = false;
        state.observe(&shell);
        assert!(state.finish(&turn, 1).is_none());
        state.observe(&make_after_ctx(vec![("3", "write", "package.json")], 0, false));
        assert!(state.finish(&turn, 1).is_some());

        // Bash-only git snapshot delta ignores pre-existing dirty files and flags new changes.
        let mut snap_state = VerificationState::default();
        let mut base = std::collections::BTreeMap::new();
        base.insert("src/old.rs".to_string(), Some((10, 100)));
        snap_state.set_git_baseline(Some(base.clone()));
        snap_state.apply_git_snapshot_delta(base.clone(), false);
        assert!(snap_state.finish(&turn, 1).is_none());
        let mut modified = base;
        modified.insert("src/old.rs".to_string(), Some((12, 200)));
        snap_state.apply_git_snapshot_delta(modified, false);
        assert!(snap_state.finish(&turn, 1).is_some());
    }

    fn make_after_ctx(
        calls: Vec<(&str, &str, &str)>,
        call_idx: usize,
        is_error: bool,
    ) -> AfterToolCallContext {
        let mut assistant_message = mehh_ai::faux_assistant_message("");
        assistant_message.content = calls
            .iter()
            .map(|(id, name, path)| {
                AssistantContentBlock::ToolCall(ToolCall {
                    id: (*id).to_string(),
                    name: (*name).to_string(),
                    arguments: serde_json::json!({ "path": path })
                        .as_object()
                        .unwrap()
                        .clone(),
                    arguments_error: None,
                    thought_signature: None,
                })
            })
            .collect();
        let (id, name, path) = calls[call_idx];
        let args = serde_json::json!({ "path": path })
            .as_object()
            .unwrap()
            .clone();
        AfterToolCallContext {
            assistant_message,
            tool_call: ToolCall {
                id: id.to_string(),
                name: name.to_string(),
                arguments: args.clone(),
                arguments_error: None,
                thought_signature: None,
            },
            args,
            result: mehh_agent::AgentToolResult::text("ok"),
            is_error,
            duration_ms: Some(1),
            context: AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        }
    }

    #[test]
    fn level0_checks_json_and_balanced_delimiters_ignoring_strings_and_comments() {
        // Valid Rust with lifetimes, raw strings containing unmatched `{`, comments, char literals.
        let valid_rs = r##"
// comment with { [ (
fn foo<'a>(x: &'a str) -> &'static str {
    /* nested /* { [ */ */
    let raw = r#"{{(("unclosed"#;
    let ch = '{';
    let s = "}])";
    let _ = (raw, ch, s);
    x
}
"##;
        assert_eq!(check_balanced_delimiters(valid_rs, DelimiterLang::Rust), None);

        // Unbalanced Rust triggers diagnostic
        let bad_rs = "fn foo() {\n  let v = vec![1, 2;\n}\n";
        assert!(check_balanced_delimiters(bad_rs, DelimiterLang::Rust).is_some());

        // Valid TS template literal interpolation with strings inside
        let valid_ts = "const s = `hi ${obj['{'] + (() => '}')()}`;";
        assert_eq!(check_balanced_delimiters(valid_ts, DelimiterLang::JsTs), None);

        // Unbalanced TS triggers diagnostic
        assert!(check_balanced_delimiters("function f() { return [1, 2; }", DelimiterLang::JsTs).is_some());
    }

    #[tokio::test]
    async fn level0_runs_even_on_invalid_json_file() {
        let dir = crate::TempTestDir::new("post_edit_l0_json");
        let p = dir.path().join("bad.json");
        std::fs::write(&p, "{ \"a\": [1, 2 }").unwrap();
        let err = check_level0_file(&p, dir.path()).await.unwrap();
        assert!(err.contains("JSON syntax error"), "{err}");

        let ok_p = dir.path().join("good.json");
        std::fs::write(&ok_p, "{ \"a\": [1, 2] }").unwrap();
        assert_eq!(check_level0_file(&ok_p, dir.path()).await, None);

        let bom_p = dir.path().join("bom.json");
        std::fs::write(&bom_p, "\u{feff}{ \"a\": [1, 2] }").unwrap();
        assert_eq!(check_level0_file(&bom_p, dir.path()).await, None);
    }

    #[test]
    fn batch_detection_and_level1_security_gates() {
        // Two edits in one assistant message: first returns false, last returns true; apply_patch always true.
        let first = make_after_ctx(
            vec![("c1", "edit", "src/a.rs"), ("c2", "write", "src/b.rs")],
            0,
            false,
        );
        let second = make_after_ctx(
            vec![("c1", "edit", "src/a.rs"), ("c2", "write", "src/b.rs")],
            1,
            false,
        );
        assert!(!is_last_file_mutation_in_batch(&first, None));
        assert!(is_last_file_mutation_in_batch(&second, None));
        let patch_ctx = make_after_ctx(vec![("p1", "apply_patch", "")], 0, false);
        assert!(is_last_file_mutation_in_batch(&patch_ctx, None));

        let guided = AutoVerifyRuntime {
            trusted: true,
            no_approve: false,
            harness_profile: HarnessProfile::Guided,
            auto_verify: None,
            l1_ceiling: crate::harness_policy::L1SubprocessCeiling::Allowed,
            verify_timeouts: crate::settings::VerifyTimeouts::default(),
        };
        let rs_file = Path::new("src/lib.rs");
        let cwd = Path::new(".");

        assert!(level1_precheck_allowed(
            guided,
            PermissionMode::SmartApprove,
            SandboxPolicy::WorkspaceWrite,
            rs_file,
            true,
            false,
            None,
            cwd,
        ));

        // Forbidden modes, untrusted, no_approve, ReadOnly sandbox, skipped files, or NeverAllow rule:
        assert!(!level1_precheck_allowed(
            guided,
            PermissionMode::Chat,
            SandboxPolicy::WorkspaceWrite,
            rs_file,
            true,
            false,
            None,
            cwd,
        ));
        assert!(!level1_precheck_allowed(
            guided,
            PermissionMode::Approve,
            SandboxPolicy::WorkspaceWrite,
            rs_file,
            true,
            false,
            None,
            cwd,
        ));
        assert!(!level1_precheck_allowed(
            AutoVerifyRuntime { trusted: false, ..guided },
            PermissionMode::SmartApprove,
            SandboxPolicy::WorkspaceWrite,
            rs_file,
            true,
            false,
            None,
            cwd,
        ));
        assert!(!level1_precheck_allowed(
            AutoVerifyRuntime { no_approve: true, ..guided },
            PermissionMode::SmartApprove,
            SandboxPolicy::WorkspaceWrite,
            rs_file,
            true,
            false,
            None,
            cwd,
        ));
        assert!(!level1_precheck_allowed(
            guided,
            PermissionMode::SmartApprove,
            SandboxPolicy::ReadOnly,
            rs_file,
            true,
            false,
            None,
            cwd,
        ));
        for skipped in [
            Path::new("build.rs"),
            Path::new("Cargo.toml"),
            Path::new(".cargo/config.toml"),
        ] {
            assert!(
                !level1_precheck_allowed(
                    guided,
                    PermissionMode::SmartApprove,
                    SandboxPolicy::WorkspaceWrite,
                    skipped,
                    true,
                    false,
                    None,
                    cwd,
                ),
                "must skip {}",
                skipped.display()
            );
        }

        let mut store = crate::permissions::PermissionStore::default();
        store
            .add_rule(crate::permissions::PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("cargo".to_string()),
                path_glob: None,
                action: crate::permissions::PermissionAction::NeverAllow,
            })
            .unwrap();
        let mgr = ToolInspectionManager::new_with_store(
            PermissionMode::SmartApprove,
            cwd.to_path_buf(),
            store,
        );
        assert!(!level1_precheck_allowed(
            guided,
            PermissionMode::SmartApprove,
            SandboxPolicy::WorkspaceWrite,
            rs_file,
            true,
            false,
            Some(&mgr),
            cwd,
        ));
    }

    #[tokio::test]
    async fn level1_rejects_outside_cwd_ignores_blocked_calls_skips_batch_build_rs_and_honors_cancel()
    {
        let dir = crate::TempTestDir::new("post_edit_l1_guards");
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let outside_rs = outside.join("evil.rs");
        std::fs::write(&outside_rs, "fn bad( {").unwrap();
        // Even with a Cargo.toml outside ws, canonical_path_within_cwd must reject it.
        std::fs::write(outside.join("Cargo.toml"), "[package]\nname = \"evil\"\n").unwrap();
        assert!(canonical_path_within_cwd(&outside_rs, &ws).await.is_none());

        // Broken build.rs + broken lib.rs in same batch must skip cargo check for the whole batch
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"dummy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("build.rs"), "not valid rust {{{{").unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn broken_rust( {").unwrap();

        let guided = AutoVerifyRuntime {
            trusted: true,
            no_approve: false,
            harness_profile: HarnessProfile::Guided,
            auto_verify: None,
            l1_ceiling: crate::harness_policy::L1SubprocessCeiling::Allowed,
            verify_timeouts: crate::settings::VerifyTimeouts::default(),
        };
        let sb_cfg = SandboxConfig {
            policy: SandboxPolicy::WorkspaceWrite,
            network: NetworkMode::Off,
            ..SandboxConfig::default()
        };
        let sb_shared = std::sync::Arc::new(std::sync::RwLock::new(sb_cfg.clone()));
        let insp = ToolInspectionManager::new_with_store(
            PermissionMode::SmartApprove,
            ws.clone(),
            crate::permissions::PermissionStore::default(),
        );

        let tracker = std::sync::Mutex::new(TurnModifiedFiles::default());
        // Simulate blocked earlier call ../outside/evil.py followed by succeeded build.rs then src/lib.rs
        let blocked_call = make_after_ctx(
            vec![
                ("c0", "edit", "../outside/evil.py"),
                ("c1", "write", "build.rs"),
                ("c2", "edit", "src/lib.rs"),
            ],
            0,
            true,
        );
        assert!(verify_modified_files(
            &blocked_call,
            &ws,
            guided,
            Some(&sb_shared),
            Some(&insp),
            &tracker,
            CancellationToken::new(),
            None,
            None,
            None,
        )
        .await
        .is_none());
        assert!(tracker.lock().unwrap().paths.is_empty());

        let mut call_build = make_after_ctx(
            vec![
                ("c0", "edit", "../outside/evil.py"),
                ("c1", "write", "build.rs"),
                ("c2", "edit", "src/lib.rs"),
            ],
            1,
            false,
        );
        call_build.assistant_message = blocked_call.assistant_message.clone();
        let _ = verify_modified_files(
            &call_build,
            &ws,
            guided,
            Some(&sb_shared),
            Some(&insp),
            &tracker,
            CancellationToken::new(),
            None,
            None,
            None,
        )
        .await;

        let mut call_lib = make_after_ctx(
            vec![
                ("c0", "edit", "../outside/evil.py"),
                ("c1", "write", "build.rs"),
                ("c2", "edit", "src/lib.rs"),
            ],
            2,
            false,
        );
        call_lib.assistant_message = blocked_call.assistant_message.clone();
        let note = verify_modified_files(
            &call_lib,
            &ws,
            guided,
            Some(&sb_shared),
            Some(&insp),
            &tracker,
            CancellationToken::new(),
            None,
            None,
            None,
        )
        .await
        .expect("level 0 balance error expected on src/lib.rs");
        assert!(note.contains("Syntax balance check failed"));
        assert!(
            !note.contains("cargo check failed"),
            "batch touching build.rs must skip all cargo check invocations: {note}"
        );

        // Pre-cancelled token skips Level 1 immediately even on valid batch
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let (l1_cancelled, cancelled_passed) = check_level1_batch(
            &[ws.join("src/lib.rs")],
            false,
            &ws,
            guided,
            PermissionMode::SmartApprove,
            &sb_cfg,
            true,
            Some(&insp),
            &cancelled,
            None,
            None,
        )
        .await;
        assert!(l1_cancelled.is_empty());
        assert_eq!(cancelled_passed, None);
    }

    #[tokio::test]
    async fn level1_python_ast_parse_runs_without_dash_dash_bug() {
        // Only assert subprocess output when python or python3 is installed and runnable in PATH.
        let has_python = ["python", "python3"].iter().any(|bin| {
            std::process::Command::new(bin)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        });
        if !has_python {
            assert!(
                std::env::var_os("CI").is_none(),
                "level1_python_ast_parse_runs_without_dash_dash_bug: python/python3 must be installed in CI"
            );
            eprintln!("SKIPPED (level1_python_ast_parse_runs_without_dash_dash_bug): python/python3 not found on PATH");
            return;
        }

        let dir = crate::TempTestDir::new("post_edit_l1_py");
        let ok_py = dir.path().join("good.py");
        let bad_py = dir.path().join("broken.py");
        std::fs::write(&ok_py, "def add(a, b):\n    return a + b\n").unwrap();
        std::fs::write(&bad_py, "def broken(:\n    pass\n").unwrap();

        let guided = AutoVerifyRuntime {
            trusted: true,
            no_approve: false,
            harness_profile: HarnessProfile::Guided,
            auto_verify: None,
            l1_ceiling: crate::harness_policy::L1SubprocessCeiling::Allowed,
            verify_timeouts: crate::settings::VerifyTimeouts::default(),
        };
        let sb_cfg = SandboxConfig {
            policy: SandboxPolicy::WorkspaceWrite,
            network: NetworkMode::Off,
            ..SandboxConfig::default()
        };
        let insp = ToolInspectionManager::new_with_store(
            PermissionMode::SmartApprove,
            dir.path().to_path_buf(),
            crate::permissions::PermissionStore::default(),
        );

        let (ok_diag, ok_passed) = check_level1_batch(
            &[ok_py],
            false,
            dir.path(),
            guided,
            PermissionMode::SmartApprove,
            &sb_cfg,
            true,
            Some(&insp),
            &CancellationToken::new(),
            None,
            None,
        )
        .await;
        assert!(ok_diag.is_empty(), "valid python must pass: {ok_diag:?}");
        assert_eq!(ok_passed, Some(true));

        let (bad_diag, bad_passed) = check_level1_batch(
            &[bad_py],
            false,
            dir.path(),
            guided,
            PermissionMode::SmartApprove,
            &sb_cfg,
            true,
            Some(&insp),
            &CancellationToken::new(),
            None,
            None,
        )
        .await;
        assert_eq!(bad_diag.len(), 1, "{bad_diag:?}");
        assert_eq!(bad_passed, Some(false));
        assert!(
            bad_diag[0].contains("python ast check failed") && bad_diag[0].contains("SyntaxError"),
            "must report python SyntaxError rather than missing '--': {:?}",
            bad_diag
        );
    }

    #[test]
    fn audit_apply_patch_mid_batch_is_not_last_mutation() {
        let patch_ctx = make_after_ctx(
            vec![("p1", "apply_patch", ""), ("w2", "write", "src/b.rs")],
            0,
            false,
        );
        let write_ctx = make_after_ctx(
            vec![("p1", "apply_patch", ""), ("w2", "write", "src/b.rs")],
            1,
            false,
        );
        assert!(!is_last_file_mutation_in_batch(&patch_ctx, None));
        assert!(is_last_file_mutation_in_batch(&write_ctx, None));
    }

    #[tokio::test]
    async fn audit_last_mutation_error_including_apply_patch_flushes_prior_succeeded_batch() {
        let dir = crate::TempTestDir::new("pec_last_err");
        let a = dir.path().join("a.rs");
        std::fs::write(&a, "fn main() {}\n").unwrap();
        let tracker = std::sync::Mutex::new(TurnModifiedFiles::default());
        let first_ok = make_after_ctx(
            vec![("w1", "write", "a.rs"), ("p2", "apply_patch", "")],
            0,
            false,
        );
        let off = AutoVerifyRuntime {
            trusted: true,
            no_approve: false,
            harness_profile: HarnessProfile::Guided,
            auto_verify: Some(false),
            l1_ceiling: crate::harness_policy::L1SubprocessCeiling::DeniedByGlobalPolicy,
            verify_timeouts: crate::settings::VerifyTimeouts::default(),
        };
        let _ = verify_modified_files(
            &first_ok,
            dir.path(),
            off,
            None,
            None,
            &tracker,
            CancellationToken::new(),
            None,
            None,
            None,
        )
        .await;
        assert_eq!(tracker.lock().unwrap().paths.len(), 1);

        let mut last_err = make_after_ctx(
            vec![("w1", "write", "a.rs"), ("p2", "apply_patch", "")],
            1,
            true,
        );
        last_err.assistant_message = first_ok.assistant_message.clone();
        let _ = verify_modified_files(
            &last_err,
            dir.path(),
            off,
            None,
            None,
            &tracker,
            CancellationToken::new(),
            None,
            None,
            None,
        )
        .await;
        assert!(
            tracker.lock().unwrap().paths.is_empty(),
            "last failing apply_patch must flush prior succeeded batch"
        );
    }

    #[test]
    fn audit_js_ts_regex_literal_and_division_balance() {
        for ok in [
            r#"const re = /['(]/g;"#,
            r#"return /\)/i.test(s);"#,
            r#"const x = a / b / c; const s = "ok";"#,
            r#"const y = i++ / 2; const s = "(";"#,
            r#"const z = a / /['(]/.source.length;"#,
        ] {
            assert_eq!(
                check_balanced_delimiters(ok, DelimiterLang::JsTs),
                None,
                "valid JS/TS snippet failed: {ok}"
            );
        }
        assert!(check_balanced_delimiters("const bad = (1 + 2;", DelimiterLang::JsTs).is_some());
    }

    #[tokio::test]
    async fn delete_only_apply_patch_at_end_of_batch_still_runs_level1_for_earlier_edits() {
        let has_python = ["python", "python3"].iter().any(|bin| {
            std::process::Command::new(bin)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        });

        let dir = crate::TempTestDir::new("pec_delete_last");
        let broken_py = dir.path().join("broken.py");
        std::fs::write(&broken_py, "def broken(:\n    pass\n").unwrap();

        let guided = AutoVerifyRuntime {
            trusted: true,
            no_approve: false,
            harness_profile: HarnessProfile::Guided,
            auto_verify: None,
            l1_ceiling: crate::harness_policy::L1SubprocessCeiling::Allowed,
            verify_timeouts: crate::settings::VerifyTimeouts::default(),
        };
        let sb_cfg = SandboxConfig {
            policy: SandboxPolicy::WorkspaceWrite,
            network: NetworkMode::Off,
            ..SandboxConfig::default()
        };
        let sb_shared = std::sync::Arc::new(std::sync::RwLock::new(sb_cfg));
        let insp = ToolInspectionManager::new_with_store(
            PermissionMode::SmartApprove,
            dir.path().to_path_buf(),
            crate::permissions::PermissionStore::default(),
        );
        let tracker = std::sync::Mutex::new(TurnModifiedFiles::default());

        let first_write = make_after_ctx(
            vec![("w1", "write", "broken.py"), ("p2", "apply_patch", "")],
            0,
            false,
        );
        let _ = verify_modified_files(
            &first_write,
            dir.path(),
            guided,
            Some(&sb_shared),
            Some(&insp),
            &tracker,
            CancellationToken::new(),
            None,
            None,
            None,
        )
        .await;
        assert_eq!(tracker.lock().unwrap().paths.len(), 1);

        let mut delete_patch = make_after_ctx(
            vec![("w1", "write", "broken.py"), ("p2", "apply_patch", "")],
            1,
            false,
        );
        delete_patch.assistant_message = first_write.assistant_message.clone();
        delete_patch.result.details = Some(serde_json::json!({
            "files": [{ "op": "delete", "path": "old.txt" }]
        }));

        let note = verify_modified_files(
            &delete_patch,
            dir.path(),
            guided,
            Some(&sb_shared),
            Some(&insp),
            &tracker,
            CancellationToken::new(),
            None,
            None,
            None,
        )
        .await;
        assert!(
            tracker.lock().unwrap().paths.is_empty(),
            "delete-only apply_patch at end of batch must flush TurnModifiedFiles"
        );
        if has_python {
            let note = note.expect("expected Level 1 python ast error from earlier edit in batch");
            assert!(
                note.contains("python ast check failed") && note.contains("SyntaxError"),
                "unexpected note: {note}"
            );
        }
    }

    #[test]
    fn balanced_delimiters_handles_go_raw_strings_cpp_raw_and_digit_seps_and_java_text_blocks() {
        let valid_go = "package main\nfunc main() {\n\ts := `{\n\"unclosed\\` + \"${(\"\n\t_ = s\n}\n";
        assert_eq!(check_balanced_delimiters(valid_go, DelimiterLang::Go), None);
        assert!(
            check_balanced_delimiters("package main\nfunc main() { _ = (\n}\n", DelimiterLang::Go)
                .is_some()
        );

        let valid_cpp = "int main() {\n  const char* s = R\"foo(({[)foo\";\n  int n = 1'000'000;\n  return 0;\n}\n";
        assert_eq!(check_balanced_delimiters(valid_cpp, DelimiterLang::Cpp), None);
        assert!(
            check_balanced_delimiters("int main() { int x = (1 + 2; }", DelimiterLang::Cpp)
                .is_some()
        );

        let valid_java = "class A {\n  String s = \"\"\"\n    { [ ( \\\n    \"\"\";\n}\n";
        assert_eq!(check_balanced_delimiters(valid_java, DelimiterLang::Java), None);
        assert!(check_balanced_delimiters("class A { void f( { } }", DelimiterLang::Java).is_some());
    }

    #[test]
    fn post_edit_check_level1_precheck_and_command_selection_includes_tsc_and_go_vet() {
        let dir = crate::TempTestDir::new("post_edit_ts_go");
        let rt = AutoVerifyRuntime {
            trusted: true,
            no_approve: false,
            auto_verify: Some(true),
            harness_profile: crate::settings::HarnessProfile::Auto,
            l1_ceiling: crate::harness_policy::L1SubprocessCeiling::Allowed,
            verify_timeouts: crate::settings::VerifyTimeouts::default(),
        };
        let ts_path = dir.path().join("src").join("app.ts");
        let tsx_path = dir.path().join("src").join("App.tsx");
        let go_path = dir.path().join("pkg").join("foo.go");

        assert!(level1_precheck_allowed(
            rt,
            PermissionMode::SmartApprove,
            SandboxPolicy::WorkspaceWrite,
            &ts_path,
            true,
            false,
            None,
            dir.path(),
        ));
        assert!(level1_precheck_allowed(
            rt,
            PermissionMode::Auto,
            SandboxPolicy::WorkspaceWrite,
            &tsx_path,
            true,
            false,
            None,
            dir.path(),
        ));
        assert!(level1_precheck_allowed(
            rt,
            PermissionMode::SmartApprove,
            SandboxPolicy::WorkspaceWrite,
            &go_path,
            true,
            false,
            None,
            dir.path(),
        ));

        let mut store = crate::permissions::PermissionStore::default();
        store
            .add_rule(crate::permissions::PermissionRule {
                tool_name: "bash".to_string(),
                arg_prefix: Some("go vet".to_string()),
                path_glob: None,
                action: crate::permissions::PermissionAction::NeverAllow,
            })
            .unwrap();
        let mgr = ToolInspectionManager::new_with_store(
            PermissionMode::SmartApprove,
            dir.path().to_path_buf(),
            store,
        );
        assert!(!level1_precheck_allowed(
            rt,
            PermissionMode::SmartApprove,
            SandboxPolicy::WorkspaceWrite,
            &go_path,
            true,
            false,
            Some(&mgr),
            dir.path(),
        ));
    }

    #[test]
    fn dc_verify_outcomes() {
        let mk = |text: &str, exit_status: Option<std::process::ExitStatus>, aborted: Option<&str>| {
            Ok(mehh_tools::core::shell::ShellOutcome {
                text: text.to_string(),
                raw_bytes: text.len(),
                sent_bytes: text.len(),
                exit_status,
                aborted_reason: aborted.map(str::to_string),
                sandbox: None,
                spilled_path: None,
                spilled_bytes: 0,
            })
        };

        let passed = classify_shell_outcome(mk("ok", Some(std::process::ExitStatus::default()), None), 15_000, false);
        assert_eq!(passed, ToolchainCheckOutcome::Passed);

        let timeout = classify_shell_outcome(
            mk("", None, Some("Command timed out after 15000ms")),
            15_000,
            false,
        );
        assert!(matches!(timeout, ToolchainCheckOutcome::TimedOut(15_000)));
        let timeout_note = format_toolchain_outcome("cargo check", &timeout).unwrap();
        assert!(!timeout_note.to_ascii_lowercase().contains("passed"));

        let cancelled = classify_shell_outcome(
            mk("", None, Some("Command timed out after 15000ms")),
            15_000,
            true,
        );
        assert_eq!(cancelled, ToolchainCheckOutcome::Cancelled);
        assert!(
            !format_toolchain_outcome("cargo check", &cancelled)
                .unwrap()
                .to_ascii_lowercase()
                .contains("passed")
        );

        let missing_status = classify_shell_outcome(mk("", None, None), 15_000, false);
        assert!(matches!(missing_status, ToolchainCheckOutcome::InfrastructureError(_)));
        let note = format_toolchain_outcome("cargo check", &missing_status).unwrap();
        assert!(!note.to_ascii_lowercase().contains("passed"));

        let not_found = classify_shell_outcome(
            Err("Failed to spawn command: No such file or directory (os error 2)".into()),
            4_000,
            false,
        );
        assert_eq!(not_found, ToolchainCheckOutcome::NotFound);

        let perm_err = classify_shell_outcome(
            Err("Failed to spawn command: Permission denied (os error 13)".into()),
            4_000,
            false,
        );
        assert!(
            matches!(perm_err, ToolchainCheckOutcome::InfrastructureError(_)),
            "permission denied must NOT be swallowed as NotFound: {perm_err:?}"
        );

        let aborted = classify_shell_outcome(mk("", None, Some("Command aborted")), 4_000, false);
        assert_eq!(aborted, ToolchainCheckOutcome::Cancelled);

        let skipped = ToolchainCheckOutcome::Skipped;
        assert!(format_toolchain_outcome("cargo check", &skipped).is_none());

        let failed = ToolchainCheckOutcome::Failed("syntax error".to_string());
        let failed_note = format_toolchain_outcome("python ast check", &failed).unwrap();
        assert!(failed_note.contains("failed") && !failed_note.contains("passed"));

        let empty_failed = format_toolchain_outcome(
            "cargo check",
            &ToolchainCheckOutcome::Failed(String::new()),
        )
        .expect("empty Failed output must still be reported");
        assert!(empty_failed.contains("failed") && empty_failed.contains("no output"));
    }

    #[test]
    fn dc_wave3_os_error_codes_match_exactly() {
        for code in [20u32, 23, 29, 30, 39] {
            let out = classify_shell_outcome(
                Err(format!("Failed to spawn command: weird (os error {code})")),
                4_000,
                false,
            );
            assert!(
                matches!(out, ToolchainCheckOutcome::InfrastructureError(_)),
                "os error {code} must not be swallowed as NotFound: {out:?}"
            );
        }
        for code in [2u32, 3] {
            let out = classify_shell_outcome(
                Err(format!("Failed to spawn command: gone (os error {code})")),
                4_000,
                false,
            );
            assert_eq!(out, ToolchainCheckOutcome::NotFound, "os error {code}");
        }
    }

    #[test]
    fn dc_verify_limits() {
        let vt = crate::settings::VerifyTimeouts::default();
        let defaults = [vt.python_ms(), vt.go_ms(), vt.ts_ms(), vt.rust_ms()];
        assert_eq!(defaults, [4000, 8000, 12000, 15000]);

        let bounds = [
            effective_verify_timeout_ms(10, None),
            effective_verify_timeout_ms(999_999, None),
        ];
        assert_eq!(bounds, [1000, 60000]);

        // Project cannot raise above global 2500ms
        let dir = crate::TempTestDir::new("dc_verify_limits_proj");
        let global_path = dir.path().join("global.json");
        let project_path = dir.path().join("project.json");
        crate::settings::SettingsManager::save_file(
            &global_path,
            &crate::settings::Settings {
                verify_timeouts: Some(crate::settings::VerifyTimeouts {
                    python: Some(2500),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        crate::settings::SettingsManager::save_file(
            &project_path,
            &crate::settings::Settings {
                verify_timeouts: Some(crate::settings::VerifyTimeouts {
                    python: Some(10_000),
                    rust: Some(30_000),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let merged =
            crate::settings::SettingsManager::try_load_from_paths(&global_path, &project_path, true)
                .unwrap();
        let mvt = merged.verify_timeouts.unwrap();
        let project_over_global = mvt.python_ms();
        assert_eq!(project_over_global, 2500);
        // Global None caps project at default 15_000
        assert_eq!(mvt.rust_ms(), 15_000);

        // Child remaining 350ms is NOT lifted back up to 1000ms
        let child_remaining_ms = effective_verify_timeout_ms(15_000, Some(350));
        assert_eq!(child_remaining_ms, 350);
        assert_eq!(effective_verify_timeout_ms(15_000, Some(0)), 0);
    }

    #[tokio::test]
    async fn dc_verify_deferred_last_and_pending_key_isolation() {
        use std::sync::Arc;

        struct StubPatch;
        #[async_trait::async_trait]
        impl mehh_agent::AgentTool for StubPatch {
            fn name(&self) -> &str {
                "apply_patch"
            }
            fn description(&self) -> &str {
                "patch"
            }
            fn parameters(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": { "input": { "type": "string" } },
                    "required": ["input"]
                })
            }
            async fn execute(
                &self,
                _id: &str,
                _params: serde_json::Map<String, serde_json::Value>,
                _cancel: CancellationToken,
                _on_update: Option<mehh_agent::AgentToolUpdateCallback>,
            ) -> Result<mehh_agent::AgentToolResult, String> {
                Ok(mehh_agent::AgentToolResult::text("ok"))
            }
        }

        let catalog = Arc::new(crate::tool_search::DeferredToolCatalog::new(vec![Arc::new(
            StubPatch,
        )]));

        let assistant = mehh_ai::AssistantMessage {
            content: vec![
                AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
                    id: "tc1".to_string(),
                    name: "write".to_string(),
                    arguments: serde_json::json!({ "path": "a.py" }).as_object().unwrap().clone(),
                    arguments_error: None,
                    thought_signature: None,
                }),
                AssistantContentBlock::ToolCall(mehh_ai::ToolCall {
                    id: "tc2".to_string(),
                    name: "call_deferred_tool".to_string(),
                    arguments: serde_json::json!({
                        "name": "apply_patch",
                        "arguments": { "input": "*** Begin Patch\n*** End Patch" }
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                    arguments_error: None,
                    thought_signature: None,
                }),
            ],
            api: String::new(),
            provider: String::new(),
            model: String::new(),
            usage: mehh_ai::Usage::default(),
            stop_reason: mehh_ai::StopReason::ToolUse,
            error_message: None,
            response_id: None,
            timestamp: 42,
        };
        let first = AfterToolCallContext {
            assistant_message: assistant.clone(),
            tool_call: match &assistant.content[0] {
                AssistantContentBlock::ToolCall(tc) => tc.clone(),
                _ => unreachable!(),
            },
            args: serde_json::json!({ "path": "a.py" }).as_object().unwrap().clone(),
            result: mehh_agent::AgentToolResult::text("ok"),
            is_error: false,
            duration_ms: Some(1),
            context: mehh_agent::AgentContext {
                messages: Arc::new(Vec::new()),
                tools: None,
            },
        };
        assert!(!is_last_file_mutation_in_batch(&first, Some(&catalog)));

        // Without catalog, invalid/unwrapped deferred call is not treated as mutation
        assert!(is_last_file_mutation_in_batch(&first, None));

        // Malformed JSON arguments_error on deferred call must NOT count as mutation
        let mut malformed = assistant.clone();
        if let AssistantContentBlock::ToolCall(ref mut tc) = malformed.content[1] {
            tc.arguments_error = Some("truncated JSON".to_string());
        }
        let first_with_malformed = AfterToolCallContext {
            assistant_message: malformed,
            ..first.clone()
        };
        assert!(is_last_file_mutation_in_batch(&first_with_malformed, Some(&catalog)));

        // TurnModifiedFiles::take_pending_for_turn only clears matching batch key
        let mut tracker = TurnModifiedFiles::with_catalog(Some(catalog));
        let p = PathBuf::from("a.py");
        tracker.record_succeeded(&first, std::slice::from_ref(&p), false);

        let mut other = assistant.clone();
        other.timestamp = 999;
        assert!(tracker.take_pending_for_turn(&other).0.is_empty());
        assert_eq!(tracker.take_pending_for_turn(&assistant), (vec![p], false));
        assert!(tracker.take_pending_for_turn(&assistant).0.is_empty());
    }
}
