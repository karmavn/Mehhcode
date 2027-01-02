use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_trait::async_trait;
use mehh_agent::{AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode};
use regex::Regex;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::core::context::{self, PathPolicy};
use crate::core::output::truncate_head;

const MAX_ANALYZE_BYTES: usize = 24_000;
const MAX_FOCUS_LINES: usize = 250;
const MAX_ANALYZE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_WALK_ENTRIES: usize = 5_000;

#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static RUST_SYMBOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[ \t]*(?:pub(?:\([^)]+\))?[ \t]+)?(?:(?:const[ \t]+)?(?:async[ \t]+)?(?:unsafe[ \t]+)?(?:extern[ \t]+(?:\x22[^\x22]+\x22[ \t]+)?)?(fn)|(?:unsafe[ \t]+)?(trait|impl)|(struct|enum|type|const|static))\b(?:[ \t]+([A-Za-z0-9_]+))?",
    )
    .expect("valid static regex")
});
#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static TS_SYMBOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^[ \t]*(?:export[ \t]+)?(?:default[ \t]+)?(?:async[ \t]+)?(function\*?|class|interface|type|const|let|var)\b(?:[ \t]+([A-Za-z0-9_]+))?",
    )
    .expect("valid static regex")
});
#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static PY_SYMBOL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([ \t]*)(?:async[ \t]+)?(def|class)[ \t]+([A-Za-z0-9_]+)")
        .expect("valid static regex")
});
#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static GO_FUNC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[ \t]*func\b(?:[ \t]+\([^)]+\))?[ \t]+([A-Za-z0-9_]+)")
        .expect("valid static regex")
});
#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static GO_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[ \t]*type[ \t]+([A-Za-z0-9_]+)[ \t]+(struct|interface)")
        .expect("valid static regex")
});

#[derive(Debug, Clone)]
pub struct AnalyzeTool {
    pub repo_map_query: bool,
    pub cwd: PathBuf,
    pub path_policy: PathPolicy,
    pub sandbox_config: Option<crate::SharedSandboxConfig>,
}

impl AnalyzeTool {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            repo_map_query: repo_map_query_enabled(),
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

#[derive(Debug, Clone)]
struct SymbolSpan {
    name: String,
    kind: String,
    start_line: usize,
    end_line: usize,
    signature: String,
}

/// Byte length of a closed Rust char literal at `start` (`'x'`, `'\n'`, `'\xNN'`,
/// `'\u{...}'`), or `None` for lifetimes, labels and prose apostrophes.
fn char_literal_byte_len(line: &str, start: usize) -> Option<usize> {
    if line.as_bytes().get(start) != Some(&b'\'') {
        return None;
    }
    let rest = line.get(start + 1..)?;
    let mut it = rest.chars();
    let first = it.next()?;
    let second = it.next()?;
    // `'ident` is a lifetime/label, never a char literal. Only a single char
    // followed by the closing quote or a backslash escape qualifies.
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

#[derive(Clone, Copy, PartialEq)]
enum BraceSyntax {
    Rust,
    JsTs,
    Go,
}

fn rust_raw_string_prefix_len(bytes: &[u8], k: usize) -> Option<(usize, usize)> {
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

/// Find the closing brace of a declaration without counting braces inside
/// strings, character literals or comments.
fn track_brace_end(masked_lines: &[String], start_idx: usize, syntax: BraceSyntax) -> usize {
    let mut depth: i32 = 0;
    let mut saw_open = false;

    for (i, line) in masked_lines.iter().enumerate().skip(start_idx) {
        if syntax == BraceSyntax::JsTs
            && !saw_open
            && i > start_idx
            && TS_SYMBOL_RE.is_match(line)
        {
            return i;
        }
        if syntax == BraceSyntax::Go
            && !saw_open
            && i > start_idx
            && (GO_FUNC_RE.is_match(line) || GO_TYPE_RE.is_match(line))
        {
            return i;
        }

        let mut last_code_byte: Option<u8> = None;
        for &b in line.as_bytes() {
            match b {
                b'{' => {
                    depth += 1;
                    saw_open = true;
                    last_code_byte = Some(b);
                }
                b'}' => {
                    depth -= 1;
                    last_code_byte = Some(b);
                    if saw_open && depth <= 0 {
                        return i + 1;
                    }
                }
                _ => {
                    if !b.is_ascii_whitespace() {
                        last_code_byte = Some(b);
                    }
                }
            }
        }

        if !saw_open && last_code_byte == Some(b';') {
            return i + 1;
        }
    }

    if saw_open {
        masked_lines.len()
    } else {
        start_idx + 1
    }
}

fn mask_non_code_lines(lines: &[&str], syntax: BraceSyntax) -> Vec<String> {
    let mut masked = Vec::with_capacity(lines.len());
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut block_comment_depth: usize = 0;
    let mut raw_hashes: Option<usize> = None;
    let mut brace_depth: i32 = 0;
    let mut template_brace_depths: Vec<i32> = Vec::new();

    for line in lines {
        let bytes = line.as_bytes();
        let mut out = String::with_capacity(line.len());
        let mut k = 0usize;

        while k < bytes.len() {
            let b = bytes[k];
            let next = bytes.get(k + 1).copied();
            let ch = if b >= 0x80 {
                line[k..].chars().next().unwrap_or('\u{fffd}')
            } else {
                b as char
            };
            let step = ch.len_utf8();

            if block_comment_depth > 0 {
                if syntax == BraceSyntax::Rust && b == b'/' && next == Some(b'*') {
                    block_comment_depth += 1;
                    out.push_str("  ");
                    k += 2;
                } else if b == b'*' && next == Some(b'/') {
                    block_comment_depth -= 1;
                    out.push_str("  ");
                    k += 2;
                } else {
                    out.push(' ');
                    k += step;
                }
                continue;
            }
            if let Some(hashes) = raw_hashes {
                if b == b'"' && (1..=hashes).all(|h| bytes.get(k + h) == Some(&b'#')) {
                    raw_hashes = None;
                    for _ in 0..=hashes {
                        out.push(' ');
                    }
                    k += 1 + hashes;
                } else {
                    out.push(' ');
                    k += step;
                }
                continue;
            }
            if let Some(q) = quote {
                if q == b'`' {
                    if syntax == BraceSyntax::Go {
                        if b == b'`' {
                            quote = None;
                        }
                        out.push(' ');
                        k += step;
                        continue;
                    }
                    if escaped {
                        escaped = false;
                        out.push(' ');
                        k += step;
                    } else if b == b'\\' {
                        escaped = true;
                        out.push(' ');
                        k += 1;
                    } else if b == b'$' && next == Some(b'{') {
                        template_brace_depths.push(brace_depth);
                        quote = None;
                        brace_depth += 1;
                        out.push_str("  ");
                        k += 2;
                    } else if b == b'`' {
                        quote = None;
                        out.push(' ');
                        k += 1;
                    } else {
                        out.push(' ');
                        k += step;
                    }
                    continue;
                }
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == q {
                    quote = None;
                }
                out.push(' ');
                k += step;
                continue;
            }

            match b {
                b'/' if next == Some(b'/') => {
                    break;
                }
                b'/' if next == Some(b'*') => {
                    block_comment_depth = 1;
                    out.push_str("  ");
                    k += 2;
                }
                b'r' | b'b' | b'c' if syntax == BraceSyntax::Rust => {
                    if let Some((prefix_len, hashes)) = rust_raw_string_prefix_len(bytes, k) {
                        raw_hashes = Some(hashes);
                        for _ in 0..prefix_len {
                            out.push(' ');
                        }
                        k += prefix_len;
                    } else {
                        out.push(if template_brace_depths.is_empty() { ch } else { ' ' });
                        k += step;
                    }
                }
                b'`' if matches!(syntax, BraceSyntax::JsTs | BraceSyntax::Go) => {
                    quote = Some(b'`');
                    out.push(' ');
                    k += 1;
                }
                b'"' => {
                    quote = Some(b'"');
                    out.push(' ');
                    k += 1;
                }
                b'\'' => match syntax {
                    BraceSyntax::Rust | BraceSyntax::Go => {
                        if let Some(len) = char_literal_byte_len(line, k) {
                            for _ in 0..len {
                                out.push(' ');
                            }
                            k += len;
                        } else {
                            out.push(if template_brace_depths.is_empty() { '\'' } else { ' ' });
                            k += 1;
                        }
                    }
                    BraceSyntax::JsTs => {
                        quote = Some(b'\'');
                        out.push(' ');
                        k += 1;
                    }
                },
                b'{' => {
                    let in_interp = !template_brace_depths.is_empty();
                    brace_depth += 1;
                    out.push(if in_interp { ' ' } else { '{' });
                    k += 1;
                }
                b'}' => {
                    brace_depth -= 1;
                    if template_brace_depths.last() == Some(&brace_depth) {
                        template_brace_depths.pop();
                        quote = Some(b'`');
                        out.push(' ');
                    } else {
                        out.push(if template_brace_depths.is_empty() { '}' } else { ' ' });
                    }
                    k += 1;
                }
                _ => {
                    out.push(if template_brace_depths.is_empty() { ch } else { ' ' });
                    k += step;
                }
            }
        }
        masked.push(out);
    }
    masked
}

fn scan_python_line(
    line: &str,
    in_triple: &mut Option<&'static str>,
    delim_depth: &mut usize,
) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    let mut single_quote: Option<u8> = None;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(marker) = *in_triple {
            if escaped {
                escaped = false;
                let step = line[i..].chars().next().map_or(1, char::len_utf8);
                i += step;
                out.push(' ');
                continue;
            }
            if b == b'\\' {
                escaped = true;
                i += 1;
                out.push(' ');
                continue;
            }
            if bytes[i..].starts_with(marker.as_bytes()) {
                *in_triple = None;
                i += 3;
                out.push_str("   ");
                continue;
            }
            let step = line[i..].chars().next().map_or(1, char::len_utf8);
            i += step;
            out.push(' ');
            continue;
        }

        if let Some(q) = single_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                single_quote = None;
            }
            let step = line[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&line[i..i + step]);
            i += step;
            continue;
        }

        if b == b'#' {
            break;
        }
        if bytes[i..].starts_with(b"\"\"\"") {
            *in_triple = Some("\"\"\"");
            i += 3;
            out.push_str("   ");
            continue;
        }
        if bytes[i..].starts_with(b"'''") {
            *in_triple = Some("'''");
            i += 3;
            out.push_str("   ");
            continue;
        }
        if b == b'"' || b == b'\'' {
            single_quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        if matches!(b, b'(' | b'[' | b'{') {
            *delim_depth += 1;
        } else if matches!(b, b')' | b']' | b'}') {
            *delim_depth = delim_depth.saturating_sub(1);
        }
        let step = line[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&line[i..i + step]);
        i += step;
    }

    out
}

fn mask_py_multiline_strings(lines: &[&str]) -> Vec<String> {
    let mut masked = Vec::with_capacity(lines.len());
    let mut in_triple: Option<&'static str> = None;
    let mut delim_depth = 0usize;
    for line in lines {
        masked.push(scan_python_line(line, &mut in_triple, &mut delim_depth));
    }
    masked
}

fn indent_width(line: &str) -> usize {
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

fn track_python_indent_end(lines: &[&str], start_idx: usize, base_indent: usize) -> usize {
    let mut end_line = start_idx + 1;
    let mut in_triple: Option<&'static str> = None;
    let mut delim_depth = 0usize;
    let _ = scan_python_line(lines[start_idx], &mut in_triple, &mut delim_depth);

    for (i, line) in lines.iter().enumerate().skip(start_idx + 1) {
        let was_in_triple = in_triple.is_some();
        let was_in_delim = delim_depth > 0;
        let trimmed = line.trim();
        if !was_in_triple && !was_in_delim {
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if indent_width(line) <= base_indent {
                return end_line;
            }
        }
        let _ = scan_python_line(line, &mut in_triple, &mut delim_depth);
        end_line = i + 1;
    }
    end_line
}

fn extract_rust_symbols(lines: &[&str]) -> Vec<SymbolSpan> {
    let masked = mask_non_code_lines(lines, BraceSyntax::Rust);
    let mut symbols = Vec::new();
    for (idx, code_line) in masked.iter().enumerate() {
        let orig_line = lines[idx];
        if let Some(caps) = RUST_SYMBOL_RE.captures(code_line) {
            let kind = caps
                .get(1)
                .or_else(|| caps.get(2))
                .or_else(|| caps.get(3))
                .map_or("", |m| m.as_str())
                .to_string();
            let name = caps.get(4).map_or_else(
                || {
                    orig_line
                        .split_whitespace()
                        .take(4)
                        .collect::<Vec<_>>()
                        .join(" ")
                },
                |m| m.as_str().to_string(),
            );
            symbols.push(SymbolSpan {
                name,
                kind,
                start_line: idx + 1,
                end_line: track_brace_end(&masked, idx, BraceSyntax::Rust),
                signature: orig_line.trim().to_string(),
            });
        }
    }
    symbols
}

fn extract_ts_symbols(lines: &[&str]) -> Vec<SymbolSpan> {
    let masked = mask_non_code_lines(lines, BraceSyntax::JsTs);
    let mut symbols = Vec::new();
    for (idx, code_line) in masked.iter().enumerate() {
        let orig_line = lines[idx];
        if let Some(caps) = TS_SYMBOL_RE.captures(code_line) {
            let kind = caps.get(1).map_or("", |m| m.as_str()).to_string();
            let trimmed = orig_line.trim_start();
            // Local `const`/`let`/`var` are not high-level declarations.
            if matches!(kind.as_str(), "const" | "let" | "var")
                && trimmed.len() != orig_line.len()
                && !trimmed.starts_with("export")
            {
                continue;
            }
            let name = caps.get(2).map_or_else(
                || {
                    trimmed
                        .split_whitespace()
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" ")
                },
                |m| m.as_str().to_string(),
            );
            symbols.push(SymbolSpan {
                name,
                kind,
                start_line: idx + 1,
                end_line: track_brace_end(&masked, idx, BraceSyntax::JsTs),
                signature: orig_line.trim().to_string(),
            });
        }
    }
    symbols
}

fn extract_py_symbols(lines: &[&str]) -> Vec<SymbolSpan> {
    let masked = mask_py_multiline_strings(lines);
    let mut symbols = Vec::new();
    for (idx, code_line) in masked.iter().enumerate() {
        let orig_line = lines[idx];
        if let Some(caps) = PY_SYMBOL_RE.captures(code_line) {
            let indent_str = caps.get(1).map_or("", |m| m.as_str());
            let kind = caps.get(2).map_or("", |m| m.as_str()).to_string();
            let name = caps.get(3).map_or("", |m| m.as_str()).to_string();
            symbols.push(SymbolSpan {
                name,
                kind,
                start_line: idx + 1,
                end_line: track_python_indent_end(lines, idx, indent_width(indent_str)),
                signature: orig_line.trim().to_string(),
            });
        }
    }
    symbols
}

fn extract_go_symbols(lines: &[&str]) -> Vec<SymbolSpan> {
    let masked = mask_non_code_lines(lines, BraceSyntax::Go);
    let mut symbols = Vec::new();
    for (idx, code_line) in masked.iter().enumerate() {
        let orig_line = lines[idx];
        if let Some(caps) = GO_FUNC_RE.captures(code_line) {
            let name = caps.get(1).map_or("", |m| m.as_str()).to_string();
            symbols.push(SymbolSpan {
                name,
                kind: "func".to_string(),
                start_line: idx + 1,
                end_line: track_brace_end(&masked, idx, BraceSyntax::Go),
                signature: orig_line.trim().to_string(),
            });
        } else if let Some(caps) = GO_TYPE_RE.captures(code_line) {
            let name = caps.get(1).map_or("", |m| m.as_str()).to_string();
            let kind = caps.get(2).map_or("", |m| m.as_str()).to_string();
            symbols.push(SymbolSpan {
                name,
                kind,
                start_line: idx + 1,
                end_line: track_brace_end(&masked, idx, BraceSyntax::Go),
                signature: orig_line.trim().to_string(),
            });
        }
    }
    symbols
}

fn extract_symbols_from_lines(path: &Path, lines: &[&str]) -> Vec<SymbolSpan> {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "rs" => extract_rust_symbols(lines),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => extract_ts_symbols(lines),
        "py" => extract_py_symbols(lines),
        "go" => extract_go_symbols(lines),
        _ => Vec::new(),
    }
}

fn extract_symbols_for_file(path: &Path, content: &str) -> Vec<SymbolSpan> {
    let lines: Vec<&str> = content.lines().collect();
    extract_symbols_from_lines(path, &lines)
}

pub fn repo_map_query_enabled() -> bool {
    matches!(option_env!("MEHH_BENCH_VARIANT"), Some("map" | "bundle"))
        && crate::bundle_mechanism_selected("map")
}

fn analyze_description(include_query: bool) -> &'static str {
    if include_query {
        "High-level structural code analyzer with zero external dependencies. Supports 'symbols' (class/function/trait signatures and line spans), 'structure' (directory tree, file counts, and extension distribution), 'focus' (extract implementation of a specific symbol), and 'repo_map' (compact multi-file workspace symbol map with optional relevance 'query')."
    } else {
        "High-level structural code analyzer with zero external dependencies. Supports 'symbols' (class/function/trait signatures and line spans), 'structure' (directory tree, file counts, and extension distribution), 'focus' (extract implementation of a specific symbol), and 'repo_map' (compact multi-file workspace symbol map)."
    }
}

fn analyze_parameters(include_query: bool) -> serde_json::Value {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "path".to_string(),
        json!({
            "type": "string",
            "description": "Path to the file or directory to analyze (relative or absolute)"
        }),
    );
    properties.insert(
        "mode".to_string(),
        json!({
            "type": "string",
            "enum": ["symbols", "structure", "focus", "repo_map"],
            "description": "Analysis mode: 'symbols', 'structure', 'focus', or 'repo_map'"
        }),
    );
    properties.insert(
        "symbol".to_string(),
        json!({
            "type": "string",
            "description": "Symbol name to focus on (required when mode is 'focus')"
        }),
    );
    properties.insert(
        "focus".to_string(),
        json!({
            "type": "string",
            "description": "Alias for 'symbol'"
        }),
    );
    properties.insert(
        "depth".to_string(),
        json!({
            "type": "integer",
            "description": "Maximum tree depth for 'structure' mode (1-5, default 2)"
        }),
    );
    if include_query {
        properties.insert(
            "query".to_string(),
            json!({
                "type": "string",
                "description": "Optional relevance query for 'repo_map' mode to prioritize matching files and symbols"
            }),
        );
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": ["path"]
    })
}

fn analyze_input_examples(include_query: bool) -> Vec<serde_json::Value> {
    let mut examples = vec![
        json!({ "path": "src/main.rs", "mode": "symbols" }),
        json!({ "path": "src/lib.rs", "mode": "focus", "symbol": "parse_config" }),
    ];
    if include_query {
        examples.push(json!({
            "path": ".",
            "mode": "repo_map",
            "query": "resolve_worker_model"
        }));
    }
    examples
}

fn clip_utf8_at_or_before(s: &str, max_bytes: usize) -> &str {
    &s[..crate::core::output::floor_char_boundary(s, max_bytes)]
}

fn exact_symbol_match(symbol_name: &str, raw_query: &str, raw_words: &[&str]) -> bool {
    symbol_name == raw_query
        || symbol_name.eq_ignore_ascii_case(raw_query)
        || raw_words
            .iter()
            .any(|w| *w == symbol_name || w.eq_ignore_ascii_case(symbol_name))
}

fn is_test_stem_part(stem_lower: &str) -> Option<String> {
    if let Some(rest) = stem_lower.strip_prefix("test_") {
        return (!rest.is_empty()).then(|| rest.to_string());
    }
    if let Some(rest) = stem_lower.strip_prefix("tests_") {
        return (!rest.is_empty()).then(|| rest.to_string());
    }
    if let Some(rest) = stem_lower.strip_prefix("spec_") {
        return (!rest.is_empty()).then(|| rest.to_string());
    }
    for suffix in ["_tests", "_test", ".tests", ".test", "_spec", ".spec"] {
        if let Some(rest) = stem_lower.strip_suffix(suffix) {
            return (!rest.is_empty()).then(|| rest.to_string());
        }
    }
    None
}

fn repo_map_file_stem(rel: &str) -> (Option<String>, bool) {
    let norm = rel.replace('\\', "/");
    let p = Path::new(&norm);
    let in_test_dir = p.parent().is_some_and(|parent| {
        parent.components().any(|c| {
            c.as_os_str().to_str().is_some_and(|seg| {
                matches!(
                    seg.to_ascii_lowercase().as_str(),
                    "tests" | "test" | "__tests__" | "__test__" | "spec" | "specs"
                )
            })
        })
    });
    let raw_stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let (base_stem, name_is_test) = if matches!(raw_stem.as_str(), "test" | "tests" | "spec") {
        (String::new(), true)
    } else if let Some(stripped) = is_test_stem_part(&raw_stem) {
        (stripped, true)
    } else {
        (raw_stem, false)
    };
    let is_test = in_test_dir || name_is_test;
    let resolved_stem = if base_stem.is_empty() || matches!(base_stem.as_str(), "mod" | "lib" | "index") {
        let mut dir = p.parent();
        let mut found = None;
        while let Some(par) = dir {
            if let Some(name) = par.file_name().and_then(|s| s.to_str()) {
                let lower = name.to_ascii_lowercase();
                if !matches!(
                    lower.as_str(),
                    "" | "src" | "tests" | "test" | "__tests__" | "__test__" | "spec" | "specs"
                ) {
                    found = Some(lower);
                    break;
                }
            }
            dir = par.parent();
        }
        found
    } else {
        Some(base_stem)
    };
    (resolved_stem, is_test)
}

fn format_repo_map_line(
    rel: &str,
    syms: &[SymbolSpan],
    query_ctx: Option<(&str, &[&str], &[String])>,
) -> String {
    let ordered: Vec<&SymbolSpan> = if let Some((raw_q, raw_words, q_tokens)) = query_ctx {
        let query_set: std::collections::HashSet<&str> =
            q_tokens.iter().map(String::as_str).collect();
        let mut scored: Vec<(u8, usize, usize, &SymbolSpan)> = syms
            .iter()
            .enumerate()
            .map(|(idx, sym)| {
                let exact = exact_symbol_match(&sym.name, raw_q, raw_words);
                let hits = crate::bm25::tokenize_terms(&sym.name)
                    .into_iter()
                    .filter(|t| query_set.contains(t.as_str()))
                    .count();
                let tier = if exact {
                    2
                } else if hits > 0 {
                    1
                } else {
                    0
                };
                (tier, hits, idx, sym)
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        scored.into_iter().map(|(_, _, _, s)| s).collect()
    } else {
        syms.iter().collect()
    };

    let sym_list: Vec<String> = ordered
        .iter()
        .take(12)
        .map(|s| format!("{} {}", s.kind, s.name))
        .collect();
    let extra = if syms.len() > 12 {
        format!(" (+{})", syms.len() - 12)
    } else {
        String::new()
    };
    format!("{rel}: {}{extra}\n", sym_list.join(", "))
}

pub fn analyze_repo_map(
    cwd: &Path,
    dir_path: &Path,
    query: Option<&str>,
    cancel: &CancellationToken,
) -> Result<String, String> {
    use std::cmp::Ordering;
    use std::collections::HashSet;

    const MAX_REPO_MAP_BYTES: usize = 6_000;
    const REPO_MAP_TRUNCATED_FOOTER: &str = "\n... [repo_map truncated at 6000 byte cap]\n";
    let explicit_protected = context::path_targets_protected_credential(cwd, dir_path);

    let trimmed_query = query.map(str::trim).unwrap_or("");
    let query_tokens = if trimmed_query.is_empty() {
        Vec::new()
    } else {
        crate::bm25::tokenize_terms(trimmed_query)
    };
    let raw_words: Vec<&str> = trimmed_query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .collect();
    let has_useful_query = !query_tokens.is_empty();

    let is_supported_src = |p: &Path| -> bool {
        matches!(
            p.extension().and_then(|e| e.to_str()).unwrap_or(""),
            "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go"
        )
    };

    let canon_cwd = context::canonicalize_lossy(cwd);
    let canon_dir = context::canonicalize_lossy(dir_path);
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();

    let mut used_shared = false;
    if let Some(sub_prefix) = context::relative_components_if_within(&canon_dir, &canon_cwd) {
        let sub_prefix = if sub_prefix == "." { String::new() } else { sub_prefix };
        let snap = crate::core::index::get_or_build_workspace_index(
            cwd,
            explicit_protected,
            Some(cancel),
        )?;
        if !(snap.truncated && !sub_prefix.is_empty()) {
            used_shared = true;
            for entry in snap.entries.iter() {
                if cancel.is_cancelled() {
                    return Err("Tool execution cancelled".to_string());
                }
                let rel_str = if sub_prefix.is_empty() {
                    entry.rel_path.as_str()
                } else {
                    match context::strip_rel_dir_prefix(&entry.rel_path, &sub_prefix) {
                        Some(s) => s,
                        None => continue,
                    }
                };
                if is_supported_src(&entry.abs_path) {
                    candidates.push((rel_str.to_string(), entry.abs_path.clone()));
                    if candidates.len() >= MAX_WALK_ENTRIES {
                        break;
                    }
                }
            }
        }
    }

    if !used_shared {
        let builder = crate::core::index::build_workspace_walker(dir_path, explicit_protected);
        for entry in builder.build().flatten() {
            if cancel.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let abs = entry.into_path();
            if !is_supported_src(&abs) {
                continue;
            }
            let rel = abs
                .strip_prefix(dir_path)
                .unwrap_or(&abs)
                .to_string_lossy()
                .replace('\\', "/");
            candidates.push((rel, abs));
            if candidates.len() >= MAX_WALK_ENTRIES {
                break;
            }
        }
    }

    let mut out = format!("Repo Map ({}):\n", dir_path.display());
    let cap_budget = MAX_REPO_MAP_BYTES.saturating_sub(REPO_MAP_TRUNCATED_FOOTER.len());
    if out.len() > cap_budget {
        out = clip_utf8_at_or_before(&out, cap_budget.saturating_sub(1)).to_string();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(REPO_MAP_TRUNCATED_FOOTER.trim_start_matches('\n'));
        return Ok(out);
    }

    let mut truncated = false;
    let mut mapped_files = 0usize;

    let read_syms = |abs: &Path| -> Option<(std::time::SystemTime, Vec<SymbolSpan>)> {
        use std::io::Read;
        let meta = std::fs::symlink_metadata(abs).ok()?;
        if !meta.file_type().is_file() || meta.len() > MAX_ANALYZE_FILE_BYTES {
            return None;
        }
        let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let file = std::fs::File::open(abs).ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_ANALYZE_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_ANALYZE_FILE_BYTES || bytes.contains(&0) {
            return None;
        }
        let content = std::str::from_utf8(&bytes).ok()?;
        let syms = extract_symbols_for_file(abs, content);
        if syms.is_empty() {
            return None;
        }
        Some((mtime, syms))
    };

    let mut append_line = |out: &mut String, line: &str| -> bool {
        if out.len().saturating_add(line.len()) <= cap_budget {
            out.push_str(line);
            mapped_files += 1;
            return true;
        }
        if mapped_files == 0 && out.len() < cap_budget {
            let rem = cap_budget.saturating_sub(out.len()).saturating_sub(1);
            let clipped = clip_utf8_at_or_before(line, rem);
            if !clipped.is_empty() {
                out.push_str(clipped);
                out.push('\n');
                mapped_files += 1;
            }
        }
        truncated = true;
        false
    };

    if !has_useful_query {
        for (rel, abs) in &candidates {
            if cancel.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            let Some((_mtime, syms)) = read_syms(abs) else {
                continue;
            };
            let line = format_repo_map_line(rel, &syms, None);
            if !append_line(&mut out, &line) {
                break;
            }
        }
    } else {
        struct RankedCandidate {
            rel: String,
            mtime: std::time::SystemTime,
            syms: Vec<SymbolSpan>,
            stem: Option<String>,
            is_test: bool,
            exact: bool,
        }

        let mut entries: Vec<RankedCandidate> = Vec::new();
        let mut docs: Vec<String> = Vec::new();
        for (rel, abs) in &candidates {
            if cancel.is_cancelled() {
                return Err("Tool execution cancelled".to_string());
            }
            let Some((mtime, syms)) = read_syms(abs) else {
                continue;
            };
            let (stem, is_test) = repo_map_file_stem(rel);
            let exact = syms
                .iter()
                .any(|s| exact_symbol_match(&s.name, trimmed_query, &raw_words));
            let sym_text: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
            docs.push(format!("{rel} {}", sym_text.join(" ")));
            entries.push(RankedCandidate {
                rel: rel.clone(),
                mtime,
                syms,
                stem,
                is_test,
                exact,
            });
        }

        let bm25_scores = crate::bm25::Bm25Index::from_texts(&docs).score_query_tokens(&query_tokens);
        let mut matched_source_stems: HashSet<String> = HashSet::new();
        for (idx, item) in entries.iter().enumerate() {
            if !item.is_test && (item.exact || bm25_scores[idx] > 0.0) {
                if let Some(ref stem) = item.stem {
                    matched_source_stems.insert(stem.clone());
                }
            }
        }

        let mut recent = vec![false; entries.len()];
        if let (Some(min_t), Some(max_t)) = (
            entries.iter().map(|e| e.mtime).min(),
            entries.iter().map(|e| e.mtime).max(),
        ) {
            if max_t > min_t {
                let top_k = entries.len().div_ceil(10).max(1);
                let mut by_mtime: Vec<usize> = (0..entries.len()).collect();
                by_mtime.sort_by(|&a, &b| {
                    entries[b]
                        .mtime
                        .cmp(&entries[a].mtime)
                        .then_with(|| entries[a].rel.cmp(&entries[b].rel))
                });
                for idx in by_mtime.into_iter().take(top_k) {
                    if entries[idx].mtime > min_t {
                        recent[idx] = true;
                    }
                }
            }
        }

        let mut order: Vec<(f64, usize)> = entries
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let mut score = bm25_scores[idx];
                if item.exact {
                    score += 8.0;
                }
                if item.is_test
                    && item
                        .stem
                        .as_ref()
                        .is_some_and(|st| matched_source_stems.contains(st))
                {
                    score += 2.0;
                }
                if recent[idx] {
                    score += 1.0;
                }
                (score, idx)
            })
            .collect();
        order.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(Ordering::Equal)
                .then_with(|| entries[a.1].rel.cmp(&entries[b.1].rel))
        });

        let query_ctx = Some((trimmed_query, raw_words.as_slice(), query_tokens.as_slice()));
        for (_, idx) in order {
            let item = &entries[idx];
            let line = format_repo_map_line(&item.rel, &item.syms, query_ctx);
            if !append_line(&mut out, &line) {
                break;
            }
        }
    }

    if mapped_files == 0 && !truncated {
        out.push_str("(no recognized source symbols found)\n");
    }
    if truncated {
        out.push_str(REPO_MAP_TRUNCATED_FOOTER.trim_start_matches('\n'));
    }
    Ok(out)
}

fn analyze_structure(
    cwd: &Path,
    dir_path: &Path,
    max_depth: usize,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let explicit_protected = context::path_targets_protected_credential(cwd, dir_path);
    let mut total_files: usize = 0;
    let mut total_dirs: usize = 0;
    let mut ext_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut tree_lines = Vec::with_capacity(300);
    let mut seen_entries: usize = 0;
    let mut truncated_walk = false;

    let mut builder = crate::core::index::build_workspace_walker(dir_path, explicit_protected);
    builder.max_depth(Some(max_depth));
    let walker = builder.build();

    let root_canon = dir_path.canonicalize().unwrap_or_else(|_| dir_path.to_path_buf());

    for result in walker {
        if cancel.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }
        let entry = match result {
            Ok(e) => e,
            Err(_) => continue,
        };
        let p = entry.path();
        if p == dir_path {
            continue;
        }

        if seen_entries >= MAX_WALK_ENTRIES {
            truncated_walk = true;
            break;
        }
        seen_entries += 1;

        let is_dir = match entry.file_type() {
            Some(ft) if ft.is_symlink() => p.is_dir(),
            Some(ft) => ft.is_dir(),
            None => p.is_dir(),
        };

        if is_dir {
            total_dirs += 1;
        } else {
            total_files += 1;
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("<none>");
            *ext_counts.entry(ext.to_string()).or_insert(0) += 1;
        }

        if tree_lines.len() < 300 {
            let rel = match p.strip_prefix(&root_canon) {
                Ok(r) => r,
                Err(_) => p.strip_prefix(dir_path).unwrap_or(p),
            };
            let depth = rel.components().count();
            let indent = "  ".repeat(depth.saturating_sub(1));
            let file_name = p.file_name().and_then(|f| f.to_str()).unwrap_or("");
            if is_dir {
                tree_lines.push(format!("{indent}├── {file_name}/"));
            } else {
                tree_lines.push(format!("{indent}├── {file_name}"));
            }
        }
    }

    let mut out = format!(
        "Directory: {}\nTotal: {} files, {} directories (depth <= {})\n",
        dir_path.display(),
        total_files,
        total_dirs,
        max_depth
    );

    if !ext_counts.is_empty() {
        let mut sorted_exts: Vec<(&String, &usize)> = ext_counts.iter().collect();
        sorted_exts.sort_by(|a, b| b.1.cmp(a.1));
        let ext_summary: Vec<String> = sorted_exts
            .into_iter()
            .take(8)
            .map(|(ext, count)| format!(".{ext} ({count})"))
            .collect();
        out.push_str(&format!("Extensions: {}\n", ext_summary.join(", ")));
    }

    out.push_str("\nTree hierarchy:\n");
    for line in &tree_lines {
        out.push_str(line);
        out.push('\n');
    }
    if seen_entries > 300 {
        out.push_str(&format!("... [{} more items not shown]\n", seen_entries - 300));
    }
    if truncated_walk {
        out.push_str(&format!("... [stopped after {MAX_WALK_ENTRIES} entries]\n"));
    }

    Ok(out)
}

fn analyze_symbols(path: &Path, content: &str) -> Result<String, String> {
    let symbols = extract_symbols_for_file(path, content);
    if symbols.is_empty() {
        return Ok(format!(
            "No high-level declarations recognized for {}. Total lines: {}",
            path.display(),
            content.lines().count()
        ));
    }

    let mut out = format!("Symbols in {} (total: {}):\n", path.display(), symbols.len());
    for sym in symbols {
        if sym.start_line == sym.end_line {
            out.push_str(&format!("  L{}: {}\n", sym.start_line, sym.signature));
        } else {
            out.push_str(&format!(
                "  L{}-{}: {}\n",
                sym.start_line, sym.end_line, sym.signature
            ));
        }
    }
    Ok(out)
}

fn analyze_focus(path: &Path, content: &str, symbol: &str) -> Result<String, String> {
    let symbol = symbol.trim();
    if symbol.is_empty() {
        return Err("Parameter 'symbol' is required for focus mode".to_string());
    }

    let lines: Vec<&str> = content.lines().collect();
    let symbols = extract_symbols_from_lines(path, &lines);
    // An exact declaration name wins over a coincidental signature substring.
    let matched = symbols
        .iter()
        .find(|s| s.name == symbol)
        .or_else(|| symbols.iter().find(|s| s.signature.contains(symbol)));

    if let Some(target) = matched {
        let start = target.start_line.saturating_sub(1);
        let end = target.end_line.min(lines.len());
        let count = end.saturating_sub(start);
        let slice_len = count.min(MAX_FOCUS_LINES);

        let mut out = format!(
            "Focus on '{}' ({}) in {} (L{}-L{}):\n\n",
            target.name, target.kind, path.display(), target.start_line, end
        );
        for i in 0..slice_len {
            out.push_str(&format!("{:4} | {}\n", start + i + 1, lines[start + i]));
        }
        if count > MAX_FOCUS_LINES {
            out.push_str(&format!(
                "\n... [Truncated remaining {} lines of symbol '{}']\n",
                count - MAX_FOCUS_LINES,
                target.name
            ));
        }
        Ok(out)
    } else {
        let matching_lines: Vec<(usize, &str)> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(symbol))
            .take(10)
            .map(|(idx, line)| (idx + 1, *line))
            .collect();

        if matching_lines.is_empty() {
            Err(format!(
                "Symbol or keyword '{}' not found in {}",
                symbol,
                path.display()
            ))
        } else {
            let mut out = format!(
                "Symbol '{}' not recognized as declaration. Matching occurrences in {}:\n",
                symbol,
                path.display()
            );
            for (line_no, text) in matching_lines {
                out.push_str(&format!("{:4} | {}\n", line_no, text.trim()));
            }
            Ok(out)
        }
    }
}

async fn read_source_for_analysis(
    path: &Path,
    path_str: &str,
    meta: &std::fs::Metadata,
) -> Result<String, String> {
    if meta.is_dir() {
        return Err(format!("Path is a directory: {}", path_str));
    }
    if !meta.file_type().is_file() {
        return Err(format!("Path is not a regular file: {}", path_str));
    }
    if meta.len() > MAX_ANALYZE_FILE_BYTES {
        return Err(format!(
            "File {} is too large to analyze ({} bytes exceeds {} byte limit)",
            path_str,
            meta.len(),
            MAX_ANALYZE_FILE_BYTES
        ));
    }
    let bytes = match crate::core::fs::read_file_bounded(path, MAX_ANALYZE_FILE_BYTES)
        .await
        .map_err(|e| format!("Failed to read file {}: {}", path_str, e))?
    {
        Some(b) => b,
        None => {
            return Err(format!(
                "File {} is too large to analyze (exceeds {} byte limit)",
                path_str, MAX_ANALYZE_FILE_BYTES
            ));
        }
    };
    // The file may be up to MAX_ANALYZE_FILE_BYTES, so sniff the whole bounded
    // slice; a NUL past byte 1024 still means the file is binary.
    if bytes.contains(&0) {
        return Err(format!("File {} appears to be binary", path_str));
    }
    Ok(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

#[async_trait]
impl AgentTool for AnalyzeTool {
    fn name(&self) -> &str {
        "analyze"
    }

    fn description(&self) -> &str {
        analyze_description(self.repo_map_query)
    }

    fn parameters(&self) -> serde_json::Value {
        analyze_parameters(self.repo_map_query)
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Parallel
    }

    fn input_examples(&self) -> Vec<serde_json::Value> {
        analyze_input_examples(self.repo_map_query)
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
        arguments: serde_json::Map<String, serde_json::Value>,
        cancellation_token: CancellationToken,
        _update_callback: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, String> {
        if cancellation_token.is_cancelled() {
            return Err("Tool execution cancelled".to_string());
        }

        let path_str = arguments
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Missing required parameter 'path'".to_string())?;

        let resolved_path = self.resolve_path(path_str)?;
        let meta = match tokio::fs::metadata(&resolved_path).await {
            Ok(m) => Some(m),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("Failed to stat {}: {}", resolved_path.display(), e)),
        };
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let mode = match arguments.get("mode").filter(|v| !v.is_null()) {
            None => {
                if is_dir {
                    "structure"
                } else {
                    "symbols"
                }
            }
            Some(v) => v
                .as_str()
                .ok_or_else(|| "Parameter 'mode' must be a string".to_string())?,
        };

        let output = match mode {
            "structure" => {
                if meta.is_none() {
                    return Err(format!("Directory not found: {}", resolved_path.display()));
                }
                if !is_dir {
                    return Err(format!(
                        "Path is not a directory: {}",
                        resolved_path.display()
                    ));
                }
                let depth = match arguments.get("depth").filter(|v| !v.is_null()) {
                    None => 2usize,
                    Some(v) => v
                        .as_u64()
                        .filter(|&n| n >= 1)
                        .ok_or_else(|| "Parameter 'depth' must be a positive integer".to_string())?
                        .min(5) as usize,
                };
                let cwd = self.cwd.clone();
                let path = resolved_path.clone();
                let token = cancellation_token.clone();
                tokio::task::spawn_blocking(move || analyze_structure(&cwd, &path, depth, &token))
                    .await
                    .map_err(|e| format!("Analyze task failed: {e}"))??
            }
            "symbols" => {
                let Some(ref file_meta) = meta else {
                    return Err(format!("File not found: {}", resolved_path.display()));
                };
                if is_dir {
                    return Err(format!(
                        "Path {} is a directory. Use mode 'structure' instead.",
                        resolved_path.display()
                    ));
                }
                let content =
                    read_source_for_analysis(&resolved_path, path_str, file_meta).await?;
                let path = resolved_path.clone();
                tokio::task::spawn_blocking(move || analyze_symbols(&path, &content))
                    .await
                    .map_err(|e| format!("Analyze task failed: {e}"))??
            }
            "focus" => {
                let Some(ref file_meta) = meta else {
                    return Err(format!("File not found: {}", resolved_path.display()));
                };
                if is_dir {
                    return Err(format!(
                        "Path {} is a directory. Use mode 'structure' instead.",
                        resolved_path.display()
                    ));
                }
                let symbol = arguments
                    .get("symbol")
                    .filter(|v| !v.is_null())
                    .or_else(|| arguments.get("focus").filter(|v| !v.is_null()))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let content =
                    read_source_for_analysis(&resolved_path, path_str, file_meta).await?;
                let path = resolved_path.clone();
                tokio::task::spawn_blocking(move || analyze_focus(&path, &content, &symbol))
                    .await
                    .map_err(|e| format!("Analyze task failed: {e}"))??
            }
            "repo_map" => {
                if meta.is_none() {
                    return Err(format!("Directory not found: {}", resolved_path.display()));
                }
                if !is_dir {
                    return Err(format!(
                        "Path is not a directory: {}",
                        resolved_path.display()
                    ));
                }
                let cwd = self.cwd.clone();
                let path = resolved_path.clone();
                let query = self.repo_map_query
                    .then(|| {
                        arguments
                            .get("query")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .flatten();
                let token = cancellation_token.clone();
                tokio::task::spawn_blocking(move || {
                    analyze_repo_map(&cwd, &path, query.as_deref(), &token)
                })
                .await
                .map_err(|e| format!("Analyze task failed: {e}"))??
            }
            unknown => {
                return Err(format!(
                    "Unknown analysis mode '{}'. Supported modes: 'symbols', 'structure', 'focus', 'repo_map'",
                    unknown
                ));
            }
        };

        let output = truncate_head(
            &output,
            MAX_ANALYZE_BYTES,
            "\n... [Output truncated to 24000 bytes. Use focus mode or specific file paths]",
        );
        Ok(AgentToolResult::text(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyze_focus_handles_rust_function_with_odd_number_of_lifetimes() {
        let content = "fn f<'a>(s: &'a str) -> &'a str {\n    s\n}\n";
        let out = analyze_focus(Path::new("lib.rs"), content, "f").expect("focus output");

        assert!(
            out.contains("(L1-L3):"),
            "focus span must cover the whole function, got: {out}"
        );
        assert!(out.contains("     s\n"), "body line missing from focus: {out}");
        assert!(out.contains("}\n"), "closing brace missing from focus: {out}");
    }

    #[test]
    fn analyze_focus_keeps_ts_single_quoted_string_braces_out_of_depth() {
        let content = "const open = 'function () {';\nfunction real() {\n  return 1;\n}\n";
        let out = analyze_focus(Path::new("app.ts"), content, "open").expect("focus output");
        assert!(
            out.contains("(L1-L1):"),
            "single-quoted TS string must not leave a brace open: {out}"
        );
    }

    #[tokio::test]
    async fn analyze_rejects_binary_with_nul_after_first_1024_bytes() {
        let dir = crate::TempTestDir::new("analyze_binary");
        let file = dir.path().join("mixed.rs");

        // First 1024 bytes are clean text; the NUL sits past the old sniff window.
        let mut data = b"pub fn visible_symbol() {}\n".to_vec();
        data.resize(2000, b' ');
        data.push(0);
        data.extend_from_slice(b"\npub fn after_nul() {}\n");
        std::fs::write(&file, &data).unwrap();

        let tool = AnalyzeTool::new(dir.path().to_path_buf());
        let mut args = serde_json::Map::new();
        args.insert("path".to_string(), serde_json::json!("mixed.rs"));
        args.insert("mode".to_string(), serde_json::json!("symbols"));

        let err = tool
            .execute("tc", args, CancellationToken::new(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("binary"),
            "a file with an embedded NUL must be refused as binary, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn analyze_focus_ignores_null_symbol_falls_back_to_focus() {
        let dir = crate::TempTestDir::new("analyze_null_alias");
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, "pub fn target_fn() -> i32 {\n    42\n}\n").unwrap();

        let tool = AnalyzeTool::new(dir.path().to_path_buf());
        let args = json!({
            "path": "lib.rs",
            "mode": "focus",
            "symbol": null,
            "focus": "target_fn"
        })
        .as_object()
        .unwrap()
        .clone();
        let res = tool
            .execute("tc", args, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("Focus on 'target_fn'"), "got: {txt}");
    }

    #[test]
    fn analyze_focus_handles_ts_backticks_rust_raw_strings_and_py_docstrings() {
        let ts = "export function tpl() {\n  const s = `unbalanced { ${ok({ a: `}` })} }`;\n  return s;\n}\nexport function after() {\n  return 1;\n}\n";
        let ts_out = analyze_focus(Path::new("app.ts"), ts, "tpl").unwrap();
        assert!(ts_out.contains("(L1-L4):"), "TS backtick leaked brace: {ts_out}");

        let rs = "pub fn raw() -> &'static str {\n    let a = r#\"{\"#;\n    let b = r\"\\\";\n    a\n}\npub fn next_fn() {}\n";
        let rs_out = analyze_focus(Path::new("lib.rs"), rs, "raw").unwrap();
        assert!(rs_out.contains("(L1-L5):"), "Rust raw string leaked brace: {rs_out}");

        let py = "def helper():\n    return 1\n\n\"\"\"\nModule docstring after function\n\"\"\"\n\ndef second():\n    return 2\n";
        let py_out = analyze_focus(Path::new("mod.py"), py, "helper").unwrap();
        assert!(
            py_out.contains("(L1-L2):"),
            "Python module docstring after function absorbed into span: {py_out}"
        );
    }

    #[test]
    fn analyze_focus_handles_go_backticks_and_nested_rust_block_comments() {
        let go_src = "func sample() string {\n\ts := `raw { brace`\n\treturn s\n}\nfunc nextGo() {}\n";
        let go_out = analyze_focus(Path::new("main.go"), go_src, "sample").unwrap();
        assert!(go_out.contains("(L1-L4):"), "Go backtick leaked brace: {go_out}");

        let rs_src = "pub fn nested() {\n    /* outer /* } inner */ } */\n    let ok = 1;\n}\npub fn after() {}\n";
        let rs_out = analyze_focus(Path::new("lib.rs"), rs_src, "nested").unwrap();
        assert!(rs_out.contains("(L1-L4):"), "Nested Rust block comment closed early: {rs_out}");
    }

    #[test]
    fn analyze_skips_commented_symbols_and_bounds_semicolon_free_ts() {
        let ts_src = "/*\nexport function fakeCommented() {}\n*/\nconst t = `\nexport function fakeTemplate() {}\n`;\nexport const A = 1\nexport function realFn() {\n  return 2;\n}\nconst after = 3; // trailing\nconst nextVal = 4;\n";
        let syms = extract_symbols_for_file(Path::new("mod.ts"), ts_src);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert!(!names.contains(&"fakeCommented"), "got: {names:?}");
        assert!(!names.contains(&"fakeTemplate"), "got: {names:?}");
        let a_sym = syms.iter().find(|s| s.name == "A").unwrap();
        assert_eq!(a_sym.end_line, 7, "semicolon-free TS const swallowed realFn: {a_sym:?}");
        let after_sym = syms.iter().find(|s| s.name == "after").unwrap();
        assert_eq!(after_sym.end_line, 11, "trailing // prevented semicolon termination: {after_sym:?}");

        let py_src = "'''\ndef fake_py():\n    pass\n'''\ndef real_py():\n    return 1\n";
        let py_syms = extract_symbols_for_file(Path::new("m.py"), py_src);
        assert_eq!(py_syms.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["real_py"]);
    }

    #[tokio::test]
    async fn analyze_structure_hides_protected_credential_files() {
        let dir = crate::TempTestDir::new("analyze_cred_filter");
        std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.path().join("auth.json"), "{}").unwrap();
        std::fs::write(dir.path().join("mcp-auth.json"), "{}").unwrap();
        std::fs::write(dir.path().join("trust.json"), "{}").unwrap();
        std::fs::write(dir.path().join(".env.local"), "SECRET=1").unwrap();

        let tool = AnalyzeTool::new(dir.path().to_path_buf());
        let args = json!({ "path": ".", "mode": "structure" })
            .as_object()
            .unwrap()
            .clone();
        let res = tool
            .execute("tc", args, CancellationToken::new(), None)
            .await
            .unwrap();
        let txt = match &res.content[0] {
            mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
            _ => panic!("expected text"),
        };
        assert!(txt.contains("main.rs"), "{txt}");
        assert!(txt.contains("(depth <= 2)"), "expected depth label in header:\n{txt}");
        for hidden in ["auth.json", "mcp-auth.json", "trust.json", ".env.local"] {
            assert!(!txt.contains(hidden), "must hide '{hidden}':\n{txt}");
        }
    }

    #[test]
    fn analyze_handles_rust_const_fn_and_python_multiline_strings_and_signatures() {
        let rs_src = concat!(
            "pub const fn answer() -> usize {\n    42\n}\n",
            "const unsafe fn raw_fn() {}\n",
            "pub const LIMIT: usize = 10;\n",
            "pub unsafe trait Marker {}\n",
            "unsafe impl Send for Foo {}\n",
        );
        let rs_syms = extract_symbols_for_file(Path::new("lib.rs"), rs_src);
        assert_eq!(rs_syms.len(), 5, "syms: {rs_syms:?}");
        assert_eq!(rs_syms[0].kind, "fn");
        assert_eq!(rs_syms[0].name, "answer");
        assert_eq!(rs_syms[1].kind, "fn");
        assert_eq!(rs_syms[1].name, "raw_fn");
        assert_eq!(rs_syms[2].kind, "const");
        assert_eq!(rs_syms[2].name, "LIMIT");
        assert_eq!(rs_syms[3].kind, "trait");
        assert_eq!(rs_syms[3].name, "Marker");
        assert_eq!(rs_syms[4].kind, "impl");
        assert_eq!(rs_syms[4].name, "Send");

        let py_src = concat!(
            "SQL = \"\"\"\n",
            "def fake_inside_sql():\n",
            "    pass\n",
            "\"\"\"\n",
            "DOC = r'''\n",
            "class FakeClass:\n",
            "    pass\n",
            "'''\n",
            "def real_fn(\n",
            "    a: int,\n",
            ") -> int:\n",
            "    query = \"\"\"\n",
            "SELECT *\n",
            "FROM t\n",
            "\"\"\"\n",
            "    return a\n",
            "def after():\n",
            "    return 1\n",
        );
        let py_syms = extract_symbols_for_file(Path::new("m.py"), py_src);
        let names: Vec<&str> = py_syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["real_fn", "after"]);
        assert_eq!(py_syms[0].start_line, 9);
        assert_eq!(py_syms[0].end_line, 16);
    }

    #[tokio::test]
    async fn analyze_repo_map_builds_compact_symbol_index_under_6kb() {
        let dir = crate::TempTestDir::new("analyze_repo_map");
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/mod_a.rs"),
            "pub struct Engine {}\npub fn start_engine() {}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "fn secret_leak() {}\n",
        )
        .unwrap();

        let tool = AnalyzeTool::new(dir.path().to_path_buf());
        let params = json!({ "path": ".", "mode": "repo_map" })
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
        assert!(txt.len() <= 6_000, "repo_map exceeded 6KB: {}", txt.len());
        assert!(txt.contains("src/mod_a.rs: struct Engine, fn start_engine"), "{txt}");
        assert!(!txt.contains("secret_leak"), "protected files must be excluded: {txt}");
    }

    #[test]
    fn js_template_literal_with_interpolation_does_not_swallow_next_declaration() {
        let src = concat!(
            "export const s = `hi ${x}`;\n",
            "export function after() {\n",
            "    return 1;\n",
            "}\n",
        );
        let syms = extract_symbols_for_file(Path::new("mod.ts"), src);
        let names: Vec<(&str, usize, usize)> = syms
            .iter()
            .map(|s| (s.name.as_str(), s.start_line, s.end_line))
            .collect();
        assert_eq!(names, vec![("s", 1, 1), ("after", 2, 4)]);
    }

    #[test]
    fn js_template_literal_with_multiline_iife_does_not_split_or_extract_inner_fn() {
        let src = concat!(
            "export const tmpl = `prefix ${(() => {\n",
            "function inner() {}\n",
            "return foo() // }\n",
            "})()}\n",
            "suffix`;\n",
            "export function next() {}\n",
        );
        let syms = extract_symbols_for_file(Path::new("tmpl.ts"), src);
        let names: Vec<(&str, usize, usize)> = syms
            .iter()
            .map(|s| (s.name.as_str(), s.start_line, s.end_line))
            .collect();
        assert_eq!(names, vec![("tmpl", 1, 5), ("next", 6, 6)]);
    }

    #[test]
    fn analyze_tool_description_mentions_repo_map() {
        let dir = crate::TempTestDir::new("analyze_desc_repo_map");
        let tool = AnalyzeTool::new(dir.path().to_path_buf());
        assert!(
            tool.description().contains("repo_map"),
            "description should document repo_map mode: {}",
            tool.description()
        );
    }

    #[tokio::test]
    async fn dc_map_query() {
        let dir = crate::TempTestDir::new("dc_map_query");
        let src = dir.path().join("src");
        let tests_dir = dir.path().join("tests");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&tests_dir).unwrap();

        // Fill >6000 bytes ahead of z_target_dispatch.rs so baseline no-query truncates before reaching it.
        for i in 0..45 {
            let mut body = String::new();
            for j in 0..10 {
                body.push_str(&format!("pub fn filler_mod_{i:02}_fn_{j}() {{}}\n"));
            }
            std::fs::write(src.join(format!("a_filler_{i:02}.rs")), body).unwrap();
        }
        let mut target_src = String::new();
        for i in 0..14 {
            target_src.push_str(&format!("pub fn helper_setup_{i:02}() {{}}\n"));
        }
        target_src.push_str("pub fn resolve_worker_model() {}\n");
        target_src.push_str("pub fn trailing_helper() {}\n");
        std::fs::write(src.join("z_target_dispatch.rs"), target_src).unwrap();
        // Sibling test sharing stem without mentioning `resolve_worker_model` must still receive +2 proximity.
        std::fs::write(
            tests_dir.join("z_target_dispatch_tests.rs"),
            "pub fn check_routing_smoke() {}\n",
        )
        .unwrap();
        // Hidden credential file must still be excluded.
        std::fs::write(dir.path().join(".env"), "fn resolve_worker_model_secret() {}\n").unwrap();

        let cancel = CancellationToken::new();
        let no_query = analyze_repo_map(dir.path(), dir.path(), None, &cancel).unwrap();
        let blank_query = analyze_repo_map(dir.path(), dir.path(), Some("   ---   "), &cancel).unwrap();
        assert_eq!(no_query, blank_query);
        assert!(no_query.len() <= 6_000);
        assert!(
            !no_query.contains("resolve_worker_model"),
            "fixture must exceed 6KB without query so baseline drops target"
        );

        let ranked =
            analyze_repo_map(dir.path(), dir.path(), Some("resolve_worker_model"), &cancel)
                .unwrap();
        assert!(ranked.contains("resolve_worker_model"), "ranked: {ranked}");
        assert!(
            ranked.contains("z_target_dispatch_tests.rs"),
            "matching stem test file must stay near target in ranked output: {ranked}"
        );
        assert!(!ranked.contains("\n... (+"), "{ranked}");
        assert!(!ranked.contains("resolve_worker_model_secret"), "{ranked}");
        assert!(ranked.len() <= 6_000, "rankedlen={}", ranked.len());

        // Tie-break by ascending path when scores match, and +1 mtime boost in newest 10%.
        let tie_dir = crate::TempTestDir::new("dc_map_tie_mtime");
        std::fs::create_dir_all(tie_dir.path().join("src")).unwrap();
        let alpha_path = tie_dir.path().join("src/a_tie.rs");
        let zulu_path = tie_dir.path().join("src/z_tie.rs");
        std::fs::write(&alpha_path, "pub fn shared_token_handler() {}\n").unwrap();
        std::fs::write(&zulu_path, "pub fn shared_token_handler() {}\n").unwrap();
        for i in 0..10 {
            std::fs::write(
                tie_dir.path().join(format!("src/other_{i:02}.rs")),
                "pub fn unrelated_item() {}\n",
            )
            .unwrap();
        }
        let tie_out =
            analyze_repo_map(tie_dir.path(), tie_dir.path(), Some("shared_token_handler"), &cancel)
                .unwrap();
        assert!(
            tie_out.find("src/a_tie.rs").unwrap() < tie_out.find("src/z_tie.rs").unwrap(),
            "equal scores must sort path ascending: {tie_out}"
        );
        // Make z_tie.rs significantly newer so it enters the top 10% mtime bucket (+1).
        let newer_time = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&zulu_path)
            .unwrap()
            .set_modified(newer_time)
            .unwrap();
        let recent_out =
            analyze_repo_map(tie_dir.path(), tie_dir.path(), Some("shared_token_handler"), &cancel)
                .unwrap();
        assert!(
            recent_out.find("src/z_tie.rs").unwrap() < recent_out.find("src/a_tie.rs").unwrap(),
            "top-10% mtime must boost z_tie.rs above a_tie.rs: {recent_out}"
        );

        // Multi-byte UTF-8 path & 6000-byte ceiling must never split UTF-8 or exceed 6000 bytes.
        assert_eq!(clip_utf8_at_or_before("aáé", 2), "a");
        let utf8_dir = crate::TempTestDir::new("dc_map_utf8");
        let seg = "áéíóú_".repeat(10);
        let nested = utf8_dir.path().join(&seg);
        std::fs::create_dir_all(&nested).unwrap();
        let mut utf8_src = String::from("pub fn target_utf8_sym() {}\n");
        for i in 0..12 {
            utf8_src.push_str(&format!("pub fn sym_{i:02}_{}() {{}}\n", "x".repeat(40)));
        }
        for f_idx in 0..10 {
            std::fs::write(nested.join(format!("{seg}_{f_idx}.rs")), &utf8_src).unwrap();
        }
        let utf8_out =
            analyze_repo_map(utf8_dir.path(), utf8_dir.path(), Some("target_utf8_sym"), &cancel)
                .unwrap();
        assert!(utf8_out.len() <= 6_000, "utf8 len={}", utf8_out.len());
        assert!(utf8_out.contains("target_utf8_sym") && utf8_out.contains("á"), "{utf8_out}");

        // Cancel stops execution cleanly.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(analyze_repo_map(dir.path(), dir.path(), Some("resolve"), &cancelled).is_err());

        // Schema contract check: `query` string property exposed when enabled and hidden on non-map baseline.
        let schema_on = analyze_parameters(true);
        assert_eq!(schema_on["properties"]["query"]["type"], "string");
        assert_eq!(schema_on["required"], json!(["path"]));
        let examples_on = analyze_input_examples(true);
        assert!(examples_on
            .iter()
            .any(|e| e.get("mode") == Some(&json!("repo_map")) && e.get("query") == Some(&json!("resolve_worker_model"))));

        let tool = AnalyzeTool::new(dir.path().to_path_buf());
        let params = tool.parameters();
        if repo_map_query_enabled() {
            assert_eq!(params["properties"]["query"]["type"], "string");
            let exec_res = tool
                .execute(
                    "tc_q",
                    json!({ "path": ".", "mode": "repo_map", "query": "resolve_worker_model" })
                        .as_object()
                        .unwrap()
                        .clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap();
            let exec_txt = match &exec_res.content[0] {
                mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
                _ => panic!("expected text"),
            };
            assert!(exec_txt.contains("resolve_worker_model"), "{exec_txt}");
        } else {
            assert!(params["properties"].get("query").is_none());
            let no_q_res = tool
                .execute(
                    "tc_no_q",
                    json!({ "path": ".", "mode": "repo_map" })
                        .as_object()
                        .unwrap()
                        .clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap();
            let ignored_q_res = tool
                .execute(
                    "tc_ign_q",
                    json!({ "path": ".", "mode": "repo_map", "query": "resolve_worker_model" })
                        .as_object()
                        .unwrap()
                        .clone(),
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap();
            let txt = |res: mehh_agent::AgentToolResult| match &res.content[0] {
                mehh_ai::ToolResultContentBlock::Text(t) => t.text.clone(),
                _ => panic!("expected text"),
            };
            assert_eq!(txt(ignored_q_res), txt(no_q_res));
        }
    }

    #[test]
    fn analyze_repo_map_skips_symlinks_and_oversized_files() {
        let dir = crate::TempTestDir::new("analyze_repo_map_bounds");
        let outside = crate::TempTestDir::new("analyze_repo_map_outside");
        let good = dir.path().join("good.rs");
        std::fs::write(&good, "pub fn visible_fn() {}\n").unwrap();

        let big = dir.path().join("oversized.rs");
        let mut big_src = String::from("pub fn oversized_fn() {}\n");
        big_src.push_str(&"a".repeat(MAX_ANALYZE_FILE_BYTES as usize + 16));
        std::fs::write(&big, big_src).unwrap();

        let ext_file = outside.path().join("ext.rs");
        std::fs::write(&ext_file, "pub fn symlink_fn() {}\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&ext_file, dir.path().join("linked.rs")).unwrap();

        let cancel = CancellationToken::new();
        let out = analyze_repo_map(dir.path(), dir.path(), None, &cancel).unwrap();
        assert!(out.contains("visible_fn"), "got: {out}");
        assert!(!out.contains("oversized_fn"), "oversized file must be skipped: {out}");
        assert!(!out.contains("symlink_fn"), "symlink must be skipped: {out}");
    }
}
