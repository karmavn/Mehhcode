//! Workspace anti-drift and anti-duplication CI guardrails.
//!
//! These checks prevent recurring regressions identified across Mehhcode audit rounds:
//! - Calling host-default shell policy helpers instead of dialect-aware ones in production code
//! - Duplicating `.exe` stripping, hardcoded `"bash" | "powershell"` shell matching, or
//!   `PosixCaseTracker` outside `mehh-execpolicy`
//! - Re-introducing ad-hoc `strip_prefix(r"\\?\")` copies beyond the legacy ratchet allowlist
//! - Bypassing `PermissionInspector::inspect_sync` in redirect URL checks
//! - Auto-scaling structural wiring invariants driven by `.agents/wiring_manifest.json`

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn load_wiring_manifest(root: &Path) -> serde_json::Value {
    let path = root.join(".agents/wiring_manifest.json");
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()))
}

fn manifest_string_list(val: &serde_json::Value, ctx: &str) -> Vec<String> {
    val.as_array()
        .unwrap_or_else(|| panic!("expected JSON array at {ctx}"))
        .iter()
        .map(|item| {
            item.as_str()
                .unwrap_or_else(|| panic!("expected string item in {ctx}"))
                .to_string()
        })
        .collect()
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("mehh-cli crate must live under workspace crates/")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("dir entry readable").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn collect_crate_rs_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut raw_files = Vec::new();
    let crates_dir = root.join("crates");
    for entry in fs::read_dir(&crates_dir).expect("crates/ directory must exist") {
        let crate_path = entry.expect("crate entry readable").path();
        let src_dir = crate_path.join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut raw_files);
        }
        let build_rs = crate_path.join("build.rs");
        if build_rs.is_file() {
            raw_files.push(build_rs);
        }
    }
    let mut out: Vec<(String, PathBuf)> = raw_files
        .into_iter()
        .map(|abs| {
            let rel = abs
                .strip_prefix(root)
                .expect("file under workspace root")
                .to_string_lossy()
                .replace('\\', "/");
            (rel, abs)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn is_pure_test_module(rel: &str) -> bool {
    rel.ends_with("/tests.rs") || rel.ends_with("_tests.rs") || rel.contains("/tests/")
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn blank_range_preserving_newlines(buf: &mut [u8], start: usize, end: usize) {
    for b in &mut buf[start..end] {
        if *b != b'\n' {
            *b = b' ';
        }
    }
}

/// Produces two 1:1 byte-aligned views of `src`:
/// - `comment_free`: comments replaced by spaces (preserves newlines and literals)
/// - `code_only`: both comments and string/char literals replaced by spaces
fn blank_comments_and_literals_paired(src: &str) -> (Vec<u8>, Vec<u8>) {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut comment_free = bytes.to_vec();
    let mut code_only = bytes.to_vec();
    let mut i = 0usize;

    while i < n {
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            blank_range_preserving_newlines(&mut comment_free, start, i);
            blank_range_preserving_newlines(&mut code_only, start, i);
            continue;
        }
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let start = i;
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            blank_range_preserving_newlines(&mut comment_free, start, i);
            blank_range_preserving_newlines(&mut code_only, start, i);
            continue;
        }
        // Raw string literal: r#"..."#, br#"..."#, cr#"..."#
        let is_raw_lit = bytes[i] == b'r'
            || (i + 1 < n && (bytes[i] == b'b' || bytes[i] == b'c') && bytes[i + 1] == b'r');
        if is_raw_lit {
            let lit_start = i;
            let left_ok = lit_start == 0 || !is_ident_byte(bytes[lit_start - 1]);
            let r_pos = if bytes[lit_start] == b'r' {
                lit_start
            } else {
                lit_start + 1
            };
            if left_ok {
                let mut j = r_pos + 1;
                while j < n && bytes[j] == b'#' {
                    j += 1;
                }
                if j < n && bytes[j] == b'"' {
                    let hashes = j - (r_pos + 1);
                    j += 1;
                    while j < n {
                        if bytes[j] == b'"'
                            && j + hashes < n
                            && bytes[j + 1..j + 1 + hashes].iter().all(|&b| b == b'#')
                        {
                            j += 1 + hashes;
                            break;
                        }
                        j += 1;
                    }
                    blank_range_preserving_newlines(&mut code_only, lit_start, j);
                    i = j;
                    continue;
                }
            }
        }
        // Normal / byte / c-string literal
        if bytes[i] == b'"'
            || (i + 1 < n
                && (bytes[i] == b'b' || bytes[i] == b'c')
                && bytes[i + 1] == b'"'
                && (i == 0 || !is_ident_byte(bytes[i - 1])))
        {
            let start = i;
            i += if bytes[i] == b'"' { 1 } else { 2 };
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            blank_range_preserving_newlines(&mut code_only, start, i);
            continue;
        }
        // Character / byte literal ('x', '\'', '\u{...}', b'x') without consuming lifetimes ('a)
        let prev_is_ident = i > 0 && is_ident_byte(bytes[i - 1]);
        let char_quote = if bytes[i] == b'\'' {
            Some(i)
        } else if !prev_is_ident && bytes[i] == b'b' && i + 1 < n && bytes[i + 1] == b'\'' {
            Some(i + 1)
        } else {
            None
        };
        if let Some(q) = char_quote {
            if q + 3 < n && bytes[q + 1] == b'\\' {
                let limit = (q + 16).min(n);
                let mut close = None;
                let mut k = q + 3;
                while k < limit && bytes[k] != b'\n' {
                    if bytes[k] == b'\'' {
                        close = Some(k);
                        break;
                    }
                    k += 1;
                }
                if let Some(end_q) = close {
                    blank_range_preserving_newlines(&mut code_only, i, end_q + 1);
                    i = end_q + 1;
                    continue;
                }
            } else if q + 1 < n && bytes[q + 1] != b'\'' && bytes[q + 1] != b'\n' {
                if let Some(ch) = src[q + 1..].chars().next() {
                    let after_ch = q + 1 + ch.len_utf8();
                    if after_ch < n && bytes[after_ch] == b'\'' {
                        blank_range_preserving_newlines(&mut code_only, i, after_ch + 1);
                        i = after_ch + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    (comment_free, code_only)
}

fn read_word(buf: &[u8], pos: usize) -> (&str, usize) {
    let mut end = pos;
    while end < buf.len() && is_ident_byte(buf[end]) {
        end += 1;
    }
    let s = std::str::from_utf8(&buf[pos..end]).unwrap_or("");
    (s, end)
}

fn skip_ws(buf: &[u8], mut pos: usize) -> usize {
    while pos < buf.len() && buf[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

fn parse_outer_attr_end(buf: &[u8], start: usize) -> Option<(usize, String)> {
    if buf.get(start) != Some(&b'#') {
        return None;
    }
    let open = skip_ws(buf, start + 1);
    if buf.get(open) != Some(&b'[') {
        return None;
    }
    let mut depth = 1usize;
    let mut i = open + 1;
    let mut compact = String::new();
    while i < buf.len() && depth > 0 {
        match buf[i] {
            b'[' => {
                depth += 1;
                compact.push('[');
            }
            b']' => {
                depth -= 1;
                if depth > 0 {
                    compact.push(']');
                }
            }
            c if !c.is_ascii_whitespace() => compact.push(c as char),
            _ => {}
        }
        i += 1;
    }
    (depth == 0).then_some((i, compact))
}

fn is_cfg_all_body_test(inner: &str) -> bool {
    let matches_test = |item: &str| {
        item == "test"
            || item
                .strip_prefix("all(")
                .and_then(|s| s.strip_suffix(')'))
                .is_some_and(is_cfg_all_body_test)
    };
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, b) in inner.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if matches_test(&inner[start..idx]) {
                    return true;
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    matches_test(&inner[start..])
}

fn is_cfg_test_attr(compact: &str) -> bool {
    compact == "cfg(test)"
        || compact
            .strip_prefix("cfg(all(")
            .and_then(|s| s.strip_suffix("))"))
            .is_some_and(is_cfg_all_body_test)
}

fn find_annotated_node_end(buf: &[u8], cursor: usize) -> usize {
    let n = buf.len();
    let mut peek = skip_ws(buf, cursor);

    let first_kw = loop {
        peek = skip_ws(buf, peek);
        if peek >= n || !is_ident_byte(buf[peek]) {
            break "";
        }
        let (word, next) = read_word(buf, peek);
        match word {
            "pub" => {
                peek = skip_ws(buf, next);
                if peek < n && buf[peek] == b'(' {
                    let mut p = 1usize;
                    peek += 1;
                    while peek < n && p > 0 {
                        match buf[peek] {
                            b'(' => p += 1,
                            b')' => p -= 1,
                            _ => {}
                        }
                        peek += 1;
                    }
                }
            }
            "default" | "async" | "unsafe" => {
                let after = skip_ws(buf, next);
                if after < n && buf[after] == b'{' {
                    peek = after;
                    break "";
                }
                peek = after;
            }
            "extern" => {
                let after = skip_ws(buf, next);
                let (next_word, _) = read_word(buf, after);
                if matches!(next_word, "fn" | "crate") || (after < n && buf[after] == b'{') {
                    peek = after;
                } else {
                    break "extern";
                }
            }
            "const" => {
                let after = skip_ws(buf, next);
                let (next_word, _) = read_word(buf, after);
                if matches!(next_word, "fn" | "unsafe" | "extern") {
                    peek = after;
                } else {
                    break "const";
                }
            }
            other => break other,
        }
    };

    let mut p = 0i32;
    let mut b = 0i32;
    let mut c = 0i32;

    if matches!(first_kw, "use" | "type" | "static" | "const" | "crate" | "let") {
        let mut k = cursor;
        while k < n {
            match buf[k] {
                b'(' => p += 1,
                b')' if p == 0 && b == 0 && c == 0 => return k,
                b')' => p -= 1,
                b'[' => b += 1,
                b']' if p == 0 && b == 0 && c == 0 => return k,
                b']' => b -= 1,
                b'{' => c += 1,
                b'}' if p == 0 && b == 0 && c == 0 => return k,
                b'}' => c -= 1,
                b';' if p == 0 && b == 0 && c == 0 => return k + 1,
                _ => {}
            }
            k += 1;
        }
        return n;
    }

    if (peek < n && buf[peek] == b'{')
        || matches!(
            first_kw,
            "mod"
                | "fn"
                | "struct"
                | "enum"
                | "union"
                | "trait"
                | "impl"
                | "extern"
                | "macro_rules"
                | "if"
                | "while"
                | "for"
                | "loop"
                | "match"
        )
    {
        let mut entered_body = false;
        let mut k = cursor;
        while k < n {
            match buf[k] {
                b'(' => p += 1,
                b')' if p == 0 && b == 0 && c == 0 => return k,
                b')' => p -= 1,
                b'[' => b += 1,
                b']' if p == 0 && b == 0 && c == 0 => return k,
                b']' => b -= 1,
                b'{' => {
                    if p == 0 && b == 0 && c == 0 {
                        entered_body = true;
                    }
                    c += 1;
                }
                b'}' if p == 0 && b == 0 && c == 0 => return k,
                b'}' => {
                    c -= 1;
                    if entered_body && p == 0 && b == 0 && c == 0 {
                        let after = skip_ws(buf, k + 1);
                        let (next_kw, _) = read_word(buf, after);
                        if first_kw == "if" && next_kw == "else" {
                            entered_body = false;
                        } else {
                            return k + 1;
                        }
                    }
                }
                b';' if !entered_body && p == 0 && b == 0 && c == 0 => return k + 1,
                _ => {}
            }
            k += 1;
        }
        return n;
    }

    let mut entered_brace = false;
    let mut k = cursor;
    while k < n {
        match buf[k] {
            b'(' => p += 1,
            b')' if p == 0 && b == 0 && c == 0 => return k,
            b')' => p -= 1,
            b'[' => b += 1,
            b']' if p == 0 && b == 0 && c == 0 => return k,
            b']' => b -= 1,
            b'{' => {
                if p == 0 && b == 0 && c == 0 {
                    entered_brace = true;
                }
                c += 1;
            }
            b'}' if p == 0 && b == 0 && c == 0 => return k,
            b'}' => {
                c -= 1;
                if entered_brace && p == 0 && b == 0 && c == 0 {
                    return k + 1;
                }
            }
            b',' | b';' if p == 0 && b == 0 && c == 0 => return k + 1,
            _ => {}
        }
        k += 1;
    }
    n
}

struct StrippedProd {
    comment_free: String,
    code_only: String,
}

fn extract_production_views(src: &str) -> StrippedProd {
    let (mut comment_free, mut code_only) = blank_comments_and_literals_paired(src);
    let n = code_only.len();
    let mut i = 0usize;
    while i < n {
        if code_only[i] == b'#' {
            if let Some((mut cursor, compact)) = parse_outer_attr_end(&code_only, i) {
                if is_cfg_test_attr(&compact) {
                    loop {
                        let ws = skip_ws(&code_only, cursor);
                        if let Some((next_end, _)) = parse_outer_attr_end(&code_only, ws) {
                            cursor = next_end;
                        } else {
                            cursor = ws;
                            break;
                        }
                    }
                    let node_end = find_annotated_node_end(&code_only, cursor);
                    blank_range_preserving_newlines(&mut comment_free, i, node_end);
                    blank_range_preserving_newlines(&mut code_only, i, node_end);
                    i = node_end;
                    continue;
                }
                i = cursor;
                continue;
            }
        }
        i += 1;
    }
    StrippedProd {
        comment_free: String::from_utf8(comment_free).expect("valid UTF-8"),
        code_only: String::from_utf8(code_only).expect("valid UTF-8"),
    }
}

fn find_disallowed_execpolicy_imports(code_only: &str) -> Vec<(usize, &'static str)> {
    let bytes = code_only.as_bytes();
    let n = bytes.len();
    let mut hits = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = code_only[from..].find("use") {
        let start = from + rel;
        let left_ok = (start == 0 || !is_ident_byte(bytes[start - 1]))
            && !(start >= 2 && &bytes[start - 2..start] == b"r#");
        let after_use = start + 3;
        let right_ok = after_use < n && bytes[after_use].is_ascii_whitespace();
        if left_ok && right_ok {
            let stmt_end = code_only[after_use..]
                .find(';')
                .map_or(n, |off| after_use + off + 1);
            let stmt = &code_only[start..stmt_end];
            if contains_ident_token(stmt, "mehh_execpolicy") && stmt.contains("mehh_execpolicy::") {
                let lineno = code_only[..start].matches('\n').count() + 1;
                for helper in ["check_prefix", "safe_rule_prefix", "is_dangerous_prefix"] {
                    if contains_ident_token(stmt, helper) {
                        hits.push((lineno, helper));
                    }
                }
                if stmt.contains("::*") || contains_brace_glob_star(stmt) {
                    hits.push((lineno, "*"));
                }
            }
        }
        from = after_use;
    }
    hits
}

fn contains_brace_glob_star(stmt: &str) -> bool {
    let bytes = stmt.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'*' {
            let mut left = idx;
            while left > 0 && bytes[left - 1].is_ascii_whitespace() {
                left -= 1;
            }
            let right = skip_ascii_ws(bytes, idx + 1);
            let left_ok = left > 0 && matches!(bytes[left - 1], b'{' | b',');
            let right_ok = right < bytes.len() && matches!(bytes[right], b',' | b'}');
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}

fn find_execpolicy_dialect_violations(rel: &str, raw_src: &str) -> Vec<String> {
    if is_pure_test_module(rel) || rel == "crates/mehh-execpolicy/src/lib.rs" {
        return Vec::new();
    }
    let views = extract_production_views(raw_src);
    let mut out = Vec::new();
    for (lineno, sym) in find_disallowed_execpolicy_imports(&views.code_only) {
        out.push(format!(
            "{rel}:{lineno}: disallowed host-default import `mehh_execpolicy::{sym}` (use explicit dialect APIs)"
        ));
    }
    for (idx, line) in views.code_only.lines().enumerate() {
        let lineno = idx + 1;
        for pat in [
            "ShellDialect::host_default(",
            "ParsedCommand::parse(",
            "mehh_execpolicy::check_prefix(",
            "mehh_execpolicy::safe_rule_prefix(",
            "mehh_execpolicy::is_dangerous_prefix(",
        ] {
            if line.contains(pat) {
                out.push(format!("{rel}:{lineno}: disallowed host-default call `{pat}` (pass explicit ShellDialect::for_tool)"));
            }
        }
        if line.contains("detect_outbound_egress_command(")
            && !(rel == "crates/mehh-coding-agent/src/tool_inspection.rs"
                && line.contains("fn detect_outbound_egress_command("))
        {
            out.push(format!("{rel}:{lineno}: disallowed tool-agnostic `detect_outbound_egress_command(` (use `detect_outbound_egress_for_tool`)"));
        }
    }
    out
}

fn find_shell_classification_duplication(rel: &str, raw_src: &str) -> Vec<String> {
    if is_pure_test_module(rel) {
        return Vec::new();
    }
    let views = extract_production_views(raw_src);
    let mut out = Vec::new();
    for (idx, line) in views.comment_free.lines().enumerate() {
        let lineno = idx + 1;
        if rel != "crates/mehh-execpolicy/src/lib.rs" && line.contains("strip_suffix(\".exe\")") {
            out.push(format!("{rel}:{lineno}: duplicate `.strip_suffix(\".exe\")` (reuse `mehh_execpolicy::executable_key`)"));
        }
        if rel != "crates/mehh-coding-agent/src/audit.rs"
            && (line.contains("\"bash\" | \"powershell\"")
                || line.contains("\"bash\"|\"powershell\"")
                || line.contains("\"powershell\" | \"bash\"")
                || line.contains("\"powershell\"|\"bash\""))
        {
            out.push(format!("{rel}:{lineno}: hardcoded `\"bash\" | \"powershell\"` match (reuse `mehh_execpolicy::is_shell_tool`)"));
        }
    }
    out
}

fn line_contains_verbatim_strip(line: &str) -> bool {
    if line.contains(r#"strip_prefix("\\\\?\\")"#) {
        return true;
    }
    let bytes = line.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = line[from..].find("strip_prefix(") {
        let mut cur = skip_ascii_ws(bytes, from + rel + "strip_prefix(".len());
        if bytes.get(cur).copied() == Some(b'r') {
            cur += 1;
            let mut hashes = 0usize;
            while bytes.get(cur).copied() == Some(b'#') {
                hashes += 1;
                cur += 1;
            }
            if line[cur..].starts_with(r#""\\?\""#) {
                let after = cur + r#""\\?\""#.len();
                if bytes[after..].iter().take(hashes).all(|&b| b == b'#')
                    && bytes.len() >= after + hashes
                {
                    let end = skip_ascii_ws(bytes, after + hashes);
                    if bytes.get(end).copied() == Some(b')') {
                        return true;
                    }
                }
            }
        }
        from += rel + "strip_prefix(".len();
    }
    false
}

fn find_verbatim_strip_in_prod(raw_src: &str) -> Vec<usize> {
    let views = extract_production_views(raw_src);
    views
        .comment_free
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| line_contains_verbatim_strip(line).then_some(idx + 1))
        .collect()
}

fn has_struct_keyword_for_tracker(line: &str) -> bool {
    let bytes = line.as_bytes();
    let n = bytes.len();
    let mut from = 0usize;
    while let Some(rel) = line[from..].find("struct") {
        let start = from + rel;
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after = start + "struct".len();
        let right_ok = after < n && bytes[after].is_ascii_whitespace();
        if left_ok && right_ok {
            let ws_end = skip_ascii_ws(bytes, after);
            if line[ws_end..].starts_with("PosixCaseTracker") {
                let end = ws_end + "PosixCaseTracker".len();
                if end == n || !is_ident_byte(bytes[end]) {
                    return true;
                }
            }
        }
        from = after;
    }
    false
}

fn find_posix_case_tracker_defs(rel: &str, raw_src: &str) -> Vec<usize> {
    if is_pure_test_module(rel) {
        return Vec::new();
    }
    let views = extract_production_views(raw_src);
    views
        .code_only
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| has_struct_keyword_for_tracker(line).then_some(idx + 1))
        .collect()
}

fn extract_brace_span(src: &str, open_brace_idx: usize) -> Option<(usize, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(open_brace_idx).copied() != Some(b'{') {
        return None;
    }
    let mut depth = 0usize;
    for (offset, &b) in bytes[open_brace_idx..].iter().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open_brace_idx, open_brace_idx + offset));
                }
            }
            _ => {}
        }
    }
    None
}

fn find_ident_bounded(src: &str, prefix: &str) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = src[from..].find(prefix) {
        let start = from + rel;
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        if left_ok {
            return Some(start);
        }
        from = start + 1;
    }
    None
}

fn extract_fn_span(src: &str, fn_sig_prefix: &str) -> Option<(usize, usize)> {
    let start = find_ident_bounded(src, fn_sig_prefix)?;
    let open_rel = src[start..].find('{')?;
    let (_, body_end) = extract_brace_span(src, start + open_rel)?;
    Some((start, body_end + 1))
}

fn extract_fn_body<'a>(src: &'a str, fn_sig_prefix: &str) -> Option<&'a str> {
    let start = find_ident_bounded(src, fn_sig_prefix)?;
    let open_rel = src[start..].find('{')?;
    let (body_start, body_end) = extract_brace_span(src, start + open_rel)?;
    Some(&src[body_start..=body_end])
}

fn skip_ascii_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

fn skip_balanced_delims(bytes: &[u8], mut pos: usize, open: u8, close: u8) -> usize {
    if bytes.get(pos).copied() != Some(open) {
        return pos;
    }
    let mut depth = 1usize;
    pos += 1;
    while pos < bytes.len() && depth > 0 {
        if bytes[pos] == open {
            depth += 1;
        } else if bytes[pos] == close {
            let is_arrow = open == b'<'
                && close == b'>'
                && pos > 0
                && matches!(bytes[pos - 1], b'-' | b'=');
            if !is_arrow {
                depth -= 1;
            }
        }
        pos += 1;
    }
    pos
}

fn extract_pub_struct_span(prod_code_only: &str, struct_name: &str) -> Option<(usize, usize)> {
    let bytes = prod_code_only.as_bytes();
    let n = bytes.len();
    let mut idx = 0usize;
    while let Some(rel) = prod_code_only[idx..].find("pub") {
        let start = idx + rel;
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after_pub = start + 3;
        let right_ok = after_pub < n
            && (bytes[after_pub].is_ascii_whitespace() || bytes[after_pub] == b'(');
        if left_ok && right_ok {
            let mut cur = skip_ascii_ws(bytes, after_pub);
            if bytes.get(cur).copied() == Some(b'(') {
                cur = skip_balanced_delims(bytes, cur, b'(', b')');
                cur = skip_ascii_ws(bytes, cur);
            }
            if prod_code_only[cur..].starts_with("struct")
                && bytes
                    .get(cur + "struct".len())
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                cur = skip_ascii_ws(bytes, cur + "struct".len());
                if prod_code_only[cur..].starts_with(struct_name) {
                    let after_name = cur + struct_name.len();
                    let name_end_ok = bytes
                        .get(after_name)
                        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'{' || *b == b'<');
                    if name_end_ok {
                        cur = skip_ascii_ws(bytes, after_name);
                        if bytes.get(cur).copied() == Some(b'<') {
                            cur = skip_balanced_delims(bytes, cur, b'<', b'>');
                            cur = skip_ascii_ws(bytes, cur);
                        }
                        if prod_code_only[cur..].starts_with("where")
                            && bytes
                                .get(cur + "where".len())
                                .is_some_and(|b| b.is_ascii_whitespace())
                        {
                            let mut angle_depth = 0usize;
                            let mut paren_depth = 0usize;
                            cur += "where".len();
                            while cur < n {
                                match bytes[cur] {
                                    b'<' => angle_depth += 1,
                                    b'>' if !(cur > 0 && matches!(bytes[cur - 1], b'-' | b'=')) => {
                                        angle_depth = angle_depth.saturating_sub(1);
                                    }
                                    b'(' => paren_depth += 1,
                                    b')' => paren_depth = paren_depth.saturating_sub(1),
                                    b'{' if angle_depth == 0 && paren_depth == 0 => break,
                                    b';' if angle_depth == 0 && paren_depth == 0 => break,
                                    _ => {}
                                }
                                cur += 1;
                            }
                        }
                        if bytes.get(cur).copied() == Some(b'{') {
                            let (_, end_brace) = extract_brace_span(prod_code_only, cur)?;
                            return Some((cur, end_brace + 1));
                        }
                    }
                }
            }
        }
        idx = after_pub;
    }
    None
}

fn extract_pub_struct_fields(prod_code_only: &str, struct_name: &str) -> Vec<String> {
    let Some((span_start, span_end)) = extract_pub_struct_span(prod_code_only, struct_name) else {
        return Vec::new();
    };
    let inner = &prod_code_only[span_start + 1..span_end - 1];
    let bytes = inner.as_bytes();
    let n = bytes.len();
    let mut fields = Vec::new();
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < n {
        let b = bytes[i];
        match b {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'p' if paren_depth == 0
                && bracket_depth == 0
                && brace_depth == 0
                && inner[i..].starts_with("pub")
                && (i == 0 || !is_ident_byte(bytes[i - 1]))
                && bytes
                    .get(i + 3)
                    .is_some_and(|next| next.is_ascii_whitespace() || *next == b'(') =>
            {
                let mut cur = skip_ascii_ws(bytes, i + 3);
                if bytes.get(cur).copied() == Some(b'(') {
                    let mut vis_depth = 1usize;
                    cur += 1;
                    while cur < n && vis_depth > 0 {
                        if bytes[cur] == b'(' {
                            vis_depth += 1;
                        } else if bytes[cur] == b')' {
                            vis_depth -= 1;
                        }
                        cur += 1;
                    }
                    cur = skip_ascii_ws(bytes, cur);
                }
                let ident_start = cur;
                if inner[cur..].starts_with("r#") {
                    cur += 2;
                }
                while cur < n && is_ident_byte(bytes[cur]) {
                    cur += 1;
                }
                if cur > ident_start {
                    let ident = &inner[ident_start..cur];
                    let after_ws = skip_ascii_ws(bytes, cur);
                    if bytes.get(after_ws).copied() == Some(b':')
                        && bytes.get(after_ws + 1).copied() != Some(b':')
                    {
                        fields.push(ident.to_string());
                        i = after_ws + 1;
                        continue;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    fields
}

fn contains_ident_token(haystack: &str, ident: &str) -> bool {
    if ident.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(ident) {
        let start = from + rel;
        let end = start + ident.len();
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

fn is_not_method_call(haystack: &str, field_end: usize) -> bool {
    let bytes = haystack.as_bytes();
    let after = skip_ascii_ws(bytes, field_end);
    bytes.get(after).copied() != Some(b'(') && !haystack[after..].starts_with("::<")
}

fn contains_ident_field_access(haystack: &str, field: &str) -> bool {
    if field.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while let Some(rel) = haystack[i..].find('.') {
        let dot = i + rel;
        let is_range = dot > 0 && bytes[dot - 1] == b'.' || bytes.get(dot + 1).copied() == Some(b'.');
        if !is_range {
            let start = skip_ascii_ws(bytes, dot + 1);
            if haystack[start..].starts_with(field) {
                let end = start + field.len();
                let right_ok = end == n || !is_ident_byte(bytes[end]);
                if right_ok && is_not_method_call(haystack, end) {
                    return true;
                }
            }
        }
        i = dot + 1;
    }
    false
}

fn contains_receiver_field_access(haystack: &str, receivers: &[&str], field: &str) -> bool {
    if field.is_empty() || receivers.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while let Some(rel) = haystack[i..].find('.') {
        let dot = i + rel;
        let is_range = dot > 0 && bytes[dot - 1] == b'.' || bytes.get(dot + 1).copied() == Some(b'.');
        if !is_range {
            let mut left = dot;
            while left > 0 && bytes[left - 1].is_ascii_whitespace() {
                left -= 1;
            }
            let mut rec_start = left;
            while rec_start > 0 && is_ident_byte(bytes[rec_start - 1]) {
                rec_start -= 1;
            }
            let receiver = &haystack[rec_start..left];
            if receivers.contains(&receiver) {
                let start = skip_ascii_ws(bytes, dot + 1);
                if haystack[start..].starts_with(field) {
                    let end = start + field.len();
                    let right_ok = end == n || !is_ident_byte(bytes[end]);
                    if right_ok && is_not_method_call(haystack, end) {
                        return true;
                    }
                }
            }
        }
        i = dot + 1;
    }
    false
}

fn struct_literal_initializes_field(prod_code_only: &str, struct_name: &str, field: &str) -> bool {
    let bytes = prod_code_only.as_bytes();
    let n = bytes.len();
    let mut from = 0usize;
    while let Some(rel) = prod_code_only[from..].find(struct_name) {
        let start = from + rel;
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after = start + struct_name.len();
        let right_ok = after == n || !is_ident_byte(bytes[after]);
        if left_ok && right_ok && !preceded_by_non_literal_kw(prod_code_only, start) {
            let cur = skip_ascii_ws(bytes, after);
            if bytes.get(cur).copied() == Some(b'{') {
                if let Some((open_idx, close_idx)) = extract_brace_span(prod_code_only, cur) {
                    let inner = &prod_code_only[open_idx + 1..close_idx];
                    let ib = inner.as_bytes();
                    let mut pd = 0usize;
                    let mut bd = 0usize;
                    let mut cd = 0usize;
                    let mut expect_field = true;
                    let mut k = 0usize;
                    while k < ib.len() {
                        match ib[k] {
                            b'(' => pd += 1,
                            b')' => pd = pd.saturating_sub(1),
                            b'[' => bd += 1,
                            b']' => bd = bd.saturating_sub(1),
                            b'{' => cd += 1,
                            b'}' => cd = cd.saturating_sub(1),
                            b',' if pd == 0 && bd == 0 && cd == 0 => {
                                expect_field = true;
                            }
                            b if expect_field
                                && pd == 0
                                && bd == 0
                                && cd == 0
                                && !b.is_ascii_whitespace() =>
                            {
                                if is_ident_byte(b) {
                                    let f_start = k;
                                    let mut f_end = k;
                                    while f_end < ib.len() && is_ident_byte(ib[f_end]) {
                                        f_end += 1;
                                    }
                                    if &inner[f_start..f_end] == field {
                                        let next = skip_ascii_ws(ib, f_end);
                                        let is_colon = ib.get(next).copied() == Some(b':')
                                            && ib.get(next + 1).copied() != Some(b':');
                                        let is_shorthand = next >= ib.len()
                                            || matches!(ib.get(next).copied(), Some(b','));
                                        if is_colon || is_shorthand {
                                            return true;
                                        }
                                    }
                                    k = f_end.saturating_sub(1);
                                }
                                expect_field = false;
                            }
                            _ => {}
                        }
                        k += 1;
                    }
                }
            }
        }
        from = after;
    }
    false
}

fn read_rust_path_last_seg(src: &str, mut pos: usize) -> Option<(&str, usize)> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    pos = skip_ascii_ws(bytes, pos);
    if src[pos..].starts_with("::") {
        pos += 2;
    }
    loop {
        pos = skip_ascii_ws(bytes, pos);
        let seg_start = pos;
        while pos < n && is_ident_byte(bytes[pos]) {
            pos += 1;
        }
        if pos == seg_start {
            break;
        }
        let seg = &src[seg_start..pos];
        let after_ws = skip_ascii_ws(bytes, pos);
        if src[after_ws..].starts_with("::") {
            pos = after_ws + 2;
        } else {
            return Some((seg, pos));
        }
    }
    None
}

fn extract_impl_trait_bodies(
    prod_code_only: &str,
    prod_comment_free: &str,
    trait_name: &str,
) -> Vec<(String, String, String)> {
    let bytes = prod_code_only.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = prod_code_only[from..].find("impl") {
        let start = from + rel;
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after_impl = start + 4;
        let right_ok = after_impl < n
            && (bytes[after_impl].is_ascii_whitespace() || bytes[after_impl] == b'<');
        if left_ok && right_ok {
            let mut cur = skip_ascii_ws(bytes, after_impl);
            if bytes.get(cur).copied() == Some(b'<') {
                cur = skip_balanced_delims(bytes, cur, b'<', b'>');
                cur = skip_ascii_ws(bytes, cur);
            }
            if let Some((last_trait_seg, after_trait)) = read_rust_path_last_seg(prod_code_only, cur) {
                if last_trait_seg == trait_name {
                    cur = skip_ascii_ws(bytes, after_trait);
                    if bytes.get(cur).copied() == Some(b'<') {
                        cur = skip_balanced_delims(bytes, cur, b'<', b'>');
                        cur = skip_ascii_ws(bytes, cur);
                    }
                    if prod_code_only[cur..].starts_with("for")
                        && bytes
                            .get(cur + 3)
                            .is_some_and(|b| b.is_ascii_whitespace())
                    {
                        let ty_pos = skip_ascii_ws(bytes, cur + 3);
                        if let Some((last_ty_seg, ty_end)) =
                            read_rust_path_last_seg(prod_code_only, ty_pos)
                        {
                            let mut brace_scan = ty_end;
                            let mut angle_depth = 0usize;
                            let mut paren_depth = 0usize;
                            let mut bracket_depth = 0usize;
                            while brace_scan < n {
                                match bytes[brace_scan] {
                                    b'<' => angle_depth += 1,
                                    b'>' if brace_scan == 0
                                        || !matches!(bytes[brace_scan - 1], b'-' | b'=') =>
                                    {
                                        angle_depth = angle_depth.saturating_sub(1);
                                    }
                                    b'(' => paren_depth += 1,
                                    b')' => paren_depth = paren_depth.saturating_sub(1),
                                    b'[' => bracket_depth += 1,
                                    b']' => bracket_depth = bracket_depth.saturating_sub(1),
                                    b'{' if angle_depth == 0
                                        && paren_depth == 0
                                        && bracket_depth == 0 =>
                                    {
                                        break;
                                    }
                                    b';' if angle_depth == 0
                                        && paren_depth == 0
                                        && bracket_depth == 0 =>
                                    {
                                        brace_scan = n;
                                        break;
                                    }
                                    _ => {}
                                }
                                brace_scan += 1;
                            }
                            if brace_scan < n && bytes[brace_scan] == b'{' {
                                if let Some((open_idx, close_idx)) =
                                    extract_brace_span(prod_code_only, brace_scan)
                                {
                                    out.push((
                                        last_ty_seg.to_string(),
                                        prod_code_only[open_idx..=close_idx].to_string(),
                                        prod_comment_free[open_idx..=close_idx].to_string(),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        from = after_impl;
    }
    out
}

fn extract_trait_impl_types(prod_code_only: &str, trait_name: &str) -> Vec<String> {
    extract_impl_trait_bodies(prod_code_only, prod_code_only, trait_name)
        .into_iter()
        .map(|(ty, _, _)| ty)
        .collect()
}

fn read_quoted_string_literal(comment_free: &str, quote_pos: usize) -> Option<(String, usize)> {
    let bytes = comment_free.as_bytes();
    if bytes.get(quote_pos).copied() != Some(b'"') {
        return None;
    }
    let mut i = quote_pos + 1;
    let mut out = String::new();
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let esc = bytes[i + 1];
            match esc {
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'\\' => out.push('\\'),
                b'"' => out.push('"'),
                b'\'' => out.push('\''),
                _ => {
                    out.push('\\');
                    out.push(esc as char);
                }
            }
            i += 2;
        } else if bytes[i] == b'"' {
            return Some((out, i + 1));
        } else {
            let ch = comment_free[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

fn read_raw_string_literal(comment_free: &str, start: usize) -> Option<(String, usize)> {
    let bytes = comment_free.as_bytes();
    let n = bytes.len();
    if start >= n {
        return None;
    }
    let is_raw = (bytes[start] == b'r'
        || (start + 1 < n
            && (bytes[start] == b'b' || bytes[start] == b'c')
            && bytes[start + 1] == b'r'))
        && (start == 0 || !is_ident_byte(bytes[start - 1]));
    if !is_raw {
        return None;
    }
    let r_pos = if bytes[start] == b'r' { start } else { start + 1 };
    let mut j = r_pos + 1;
    while j < n && bytes[j] == b'#' {
        j += 1;
    }
    if j >= n || bytes[j] != b'"' {
        return None;
    }
    let hashes = j - (r_pos + 1);
    let content_start = j + 1;
    let mut k = content_start;
    while k < n {
        if bytes[k] == b'"'
            && k + 1 + hashes <= n
            && bytes[k + 1..k + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some((
                comment_free[content_start..k].to_string(),
                k + 1 + hashes,
            ));
        }
        k += 1;
    }
    None
}

fn extract_string_literals(comment_free_slice: &str) -> Vec<String> {
    let bytes = comment_free_slice.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < n {
        if let Some((lit, next_i)) = read_raw_string_literal(comment_free_slice, i) {
            out.push(lit);
            i = next_i;
            continue;
        }
        if bytes[i] == b'"' {
            if let Some((lit, next_i)) = read_quoted_string_literal(comment_free_slice, i) {
                out.push(lit);
                i = next_i;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn extract_match_arm_string_literals(
    code_only_match_body: &str,
    comment_free_match_body: &str,
) -> BTreeSet<String> {
    assert_eq!(
        code_only_match_body.len(),
        comment_free_match_body.len(),
        "code_only and comment_free match bodies must be 1:1 byte-aligned"
    );
    let co = code_only_match_body.as_bytes();
    let cf = comment_free_match_body.as_bytes();
    let n = co.len();
    let mut out = BTreeSet::new();
    if n < 2 || co[0] != b'{' {
        return out;
    }
    let mut brace_depth = 1usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut in_pattern = true;
    let mut in_guard = false;
    let mut body_is_block = false;
    let mut i = 1usize;
    while i < n {
        if co[i] == b' ' {
            if let Some((lit, next_i)) = read_raw_string_literal(comment_free_match_body, i) {
                if brace_depth == 1
                    && paren_depth == 0
                    && bracket_depth == 0
                    && in_pattern
                    && !in_guard
                {
                    out.insert(lit);
                }
                i = next_i;
                continue;
            }
            if cf[i] == b'"' {
                if let Some((lit, next_i)) = read_quoted_string_literal(comment_free_match_body, i) {
                    if brace_depth == 1
                        && paren_depth == 0
                        && bracket_depth == 0
                        && in_pattern
                        && !in_guard
                    {
                        out.insert(lit);
                    }
                    i = next_i;
                    continue;
                }
            }
        }
        if brace_depth == 1 && paren_depth == 0 && bracket_depth == 0 && in_pattern {
            if !in_guard
                && co[i..].starts_with(b"if")
                && (i == 0 || !is_ident_byte(co[i - 1]))
                && (i + 2 == n || !is_ident_byte(co[i + 2]))
            {
                in_guard = true;
                i += 2;
                continue;
            }
            if i + 1 < n && co[i] == b'=' && co[i + 1] == b'>' {
                in_pattern = false;
                in_guard = false;
                let after_ws = skip_ascii_ws(co, i + 2);
                body_is_block = co.get(after_ws).copied() == Some(b'{');
                i += 2;
                continue;
            }
        }
        match co[i] {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                if brace_depth == 0 {
                    break;
                }
                if brace_depth == 1
                    && paren_depth == 0
                    && bracket_depth == 0
                    && !in_pattern
                    && body_is_block
                {
                    in_pattern = true;
                    body_is_block = false;
                }
            }
            b',' if brace_depth == 1
                && paren_depth == 0
                && bracket_depth == 0
                && !in_pattern =>
            {
                in_pattern = true;
                body_is_block = false;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

fn extract_pub_enum_variants(prod_code_only: &str, enum_name: &str) -> Vec<String> {
    let bytes = prod_code_only.as_bytes();
    let n = bytes.len();
    let mut idx = 0usize;
    let mut span = None;
    while let Some(rel) = prod_code_only[idx..].find("pub") {
        let start = idx + rel;
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after_pub = start + 3;
        let right_ok = after_pub < n
            && (bytes[after_pub].is_ascii_whitespace() || bytes[after_pub] == b'(');
        if left_ok && right_ok {
            let mut cur = skip_ascii_ws(bytes, after_pub);
            if bytes.get(cur).copied() == Some(b'(') {
                cur = skip_balanced_delims(bytes, cur, b'(', b')');
                cur = skip_ascii_ws(bytes, cur);
            }
            if prod_code_only[cur..].starts_with("enum")
                && bytes.get(cur + 4).is_some_and(|b| b.is_ascii_whitespace())
            {
                cur = skip_ascii_ws(bytes, cur + 4);
                let ident_start = cur;
                while cur < n && is_ident_byte(bytes[cur]) {
                    cur += 1;
                }
                if &prod_code_only[ident_start..cur] == enum_name {
                    cur = skip_ascii_ws(bytes, cur);
                    if bytes.get(cur).copied() == Some(b'<') {
                        cur = skip_balanced_delims(bytes, cur, b'<', b'>');
                        cur = skip_ascii_ws(bytes, cur);
                    }
                    if bytes.get(cur).copied() == Some(b'{') {
                        if let Some((open_idx, close_idx)) = extract_brace_span(prod_code_only, cur)
                        {
                            span = Some((open_idx, close_idx + 1));
                            break;
                        }
                    }
                }
            }
        }
        idx = after_pub;
    }
    let Some((span_start, span_end)) = span else {
        return Vec::new();
    };
    let inner = &prod_code_only[span_start + 1..span_end - 1];
    let ib = inner.as_bytes();
    let mut variants = Vec::new();
    let mut i = 0usize;
    let mut expecting_variant = true;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    while i < ib.len() {
        let b = ib[i];
        if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 && expecting_variant {
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if b == b'#' {
                let after_hash = skip_ascii_ws(ib, i + 1);
                if ib.get(after_hash).copied() == Some(b'[') {
                    i = skip_balanced_delims(ib, after_hash, b'[', b']');
                    continue;
                }
            }
            if is_ident_byte(b) {
                let v_start = i;
                while i < ib.len() && is_ident_byte(ib[i]) {
                    i += 1;
                }
                variants.push(inner[v_start..i].to_string());
                expecting_variant = false;
                continue;
            }
        }
        match b {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b',' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                expecting_variant = true;
            }
            _ => {}
        }
        i += 1;
    }
    variants
}

fn preceded_by_non_literal_kw(src: &str, ident_start: usize) -> bool {
    let mut end = ident_start;
    let bytes = src.as_bytes();
    loop {
        while end > 0 && bytes[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        if end >= 2 && &bytes[end - 2..end] == b"::" {
            end -= 2;
            while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            let prev_end = end;
            while end > 0 && is_ident_byte(bytes[end - 1]) {
                end -= 1;
            }
            if end == prev_end {
                break;
            }
            continue;
        }
        break;
    }
    if end >= 2 && &bytes[end - 2..end] == b"->" {
        return true;
    }
    for kw in ["struct", "let", "impl", "trait", "enum"] {
        if end >= kw.len() && &bytes[end - kw.len()..end] == kw.as_bytes() {
            let before = end - kw.len();
            if before == 0 || !is_ident_byte(bytes[before - 1]) {
                return true;
            }
        }
    }
    false
}

fn has_struct_update_rest(brace_body: &str) -> bool {
    let bytes = brace_body.as_bytes();
    let n = bytes.len();
    if n < 2 || bytes[0] != b'{' {
        return false;
    }
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 1usize;
    let mut last_non_ws = b'{';
    let mut i = 1usize;
    while i < n {
        let ch = bytes[i];
        if brace_depth == 1
            && paren_depth == 0
            && bracket_depth == 0
            && brace_body[i..].starts_with("..")
            && bytes.get(i + 2).copied() != Some(b'.')
            && (last_non_ws == b'{' || last_non_ws == b',')
        {
            let after = skip_ascii_ws(bytes, i + 2);
            if after < n && bytes[after] != b'}' {
                return true;
            }
        }
        match ch {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'{' => brace_depth += 1,
            b'}' => {
                brace_depth -= 1;
                if brace_depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        if !ch.is_ascii_whitespace() {
            last_non_ws = ch;
        }
        i += 1;
    }
    false
}

fn find_struct_update_shorthands(prod_code_only: &str, struct_name: &str) -> Vec<usize> {
    let bytes = prod_code_only.as_bytes();
    let n = bytes.len();
    let mut hits = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = prod_code_only[from..].find(struct_name) {
        let start = from + rel;
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after = start + struct_name.len();
        let right_ok = after == n || !is_ident_byte(bytes[after]);
        if left_ok && right_ok && !preceded_by_non_literal_kw(prod_code_only, start) {
            let cur = skip_ascii_ws(bytes, after);
            if bytes.get(cur).copied() == Some(b'{') {
                if let Some((open_idx, close_idx)) = extract_brace_span(prod_code_only, cur) {
                    if has_struct_update_rest(&prod_code_only[open_idx..=close_idx]) {
                        let lineno = prod_code_only[..open_idx].matches('\n').count() + 1;
                        hits.push(lineno);
                    }
                }
            }
        }
        from = after;
    }
    hits
}

#[test]
fn production_execpolicy_calls_pass_explicit_dialect() {
    let root = workspace_root();
    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        let src = fs::read_to_string(&abs).expect("readable source");
        violations.extend(find_execpolicy_dialect_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Host-default or tool-agnostic shell policy calls found in production code:\n{}",
        violations.join("\n")
    );
}

#[test]
fn production_shell_classification_uses_execpolicy_helpers() {
    let root = workspace_root();
    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        let src = fs::read_to_string(&abs).expect("readable source");
        violations.extend(find_shell_classification_duplication(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Duplicated shell classification / executable stripping found in production code:\n{}",
        violations.join("\n")
    );
}

#[test]
fn production_verbatim_prefix_strip_ratchet() {
    let root = workspace_root();
    let manifest = load_wiring_manifest(&root);
    let legacy_list = manifest_string_list(
        &manifest["legacy_verbatim_strip_files"],
        "legacy_verbatim_strip_files",
    );
    let allowed: BTreeSet<String> = legacy_list.into_iter().collect();
    let mut unauthorized = Vec::new();
    let mut seen_allowed = BTreeSet::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        if is_pure_test_module(&rel) {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable source");
        let hits = find_verbatim_strip_in_prod(&src);
        if !hits.is_empty() {
            if allowed.contains(rel.as_str()) {
                seen_allowed.insert(rel);
            } else {
                for line in hits {
                    unauthorized.push(format!("{rel}:{line}: new duplicate Windows verbatim prefix strip outside legacy ratchet"));
                }
            }
        }
    }
    assert!(
        unauthorized.is_empty(),
        "New duplicated `\\\\?\\` stripping detected:\n{}",
        unauthorized.join("\n")
    );
    let stale: Vec<&str> = allowed
        .iter()
        .map(String::as_str)
        .filter(|entry| !seen_allowed.contains(*entry))
        .collect();
    assert!(
        stale.is_empty(),
        "legacy_verbatim_strip_files in .agents/wiring_manifest.json contains entries that no longer strip `\\\\?\\`; tighten the ratchet allowlist: {stale:?}"
    );
}

#[test]
fn production_redirect_policy_uses_permission_inspector() {
    let root = workspace_root();
    let path = root.join("crates/mehh-coding-agent/src/tool_inspection.rs");
    let src = fs::read_to_string(&path).expect("tool_inspection.rs readable");
    let views = extract_production_views(&src);
    let body = extract_fn_body(&views.code_only, "fn check_redirect_url_policy(")
        .expect("check_redirect_url_policy must exist in tool_inspection.rs");
    assert!(
        body.contains("inspect_sync("),
        "check_redirect_url_policy must route through PermissionInspector::inspect_sync"
    );
    assert!(
        !body.contains("store().evaluate(") && !body.contains("evaluate_with_targets("),
        "check_redirect_url_policy must not bypass PermissionInspector via store().evaluate*()"
    );
}

#[test]
fn production_posix_case_tracker_has_single_definition() {
    let root = workspace_root();
    let mut defs = Vec::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        let src = fs::read_to_string(&abs).expect("readable source");
        for line in find_posix_case_tracker_defs(&rel, &src) {
            defs.push(format!("{rel}:{line}"));
        }
    }
    assert_eq!(
        defs.len(),
        1,
        "Expected a single PosixCaseTracker definition in mehh-execpolicy, found: {defs:?}"
    );
    assert!(
        defs[0].starts_with("crates/mehh-execpolicy/src/lib.rs:"),
        "PosixCaseTracker must live in crates/mehh-execpolicy/src/lib.rs, found: {defs:?}"
    );
}

#[test]
fn helpers_catch_synthetic_violations_and_ignore_cfg_test_and_comments() {
    let prod_violation = r#"
fn f(cmd: &str) {
    let _ = ParsedCommand::parse(cmd);
    let _ = mehh_execpolicy::check_prefix("git", cmd);
    let _ = detect_outbound_egress_command(cmd);
}
"#;
    assert_eq!(
        find_execpolicy_dialect_violations("crates/mehh-coding-agent/src/foo.rs", prod_violation).len(),
        3
    );

    let safe_tests_and_comments = r#"
// ParsedCommand::parse("x") in comment
fn ok() {
    let _ = "ParsedCommand::parse(\"x\")";
}
#[cfg(test)]
mod tests {
    fn t() {
        let _ = ParsedCommand::parse("x");
        let _ = "bash" | "powershell";
        let _ = "a.exe".strip_suffix(".exe");
    }
}
"#;
    assert!(
        find_execpolicy_dialect_violations("crates/mehh-coding-agent/src/foo.rs", safe_tests_and_comments).is_empty()
    );
    assert!(
        find_shell_classification_duplication("crates/mehh-coding-agent/src/foo.rs", safe_tests_and_comments).is_empty()
    );

    let dup_shell = r#"
fn bad(name: &str) -> bool {
    let _ = name.strip_suffix(".exe");
    matches!(name, "bash" | "powershell")
}
"#;
    assert_eq!(
        find_shell_classification_duplication("crates/mehh-coding-agent/src/other.rs", dup_shell).len(),
        2
    );
}

#[test]
fn wiring_manifest_exists_valid_and_matches_auto_discovered_families() {
    let root = workspace_root();
    let manifest = load_wiring_manifest(&root);

    let mut listed_files = Vec::new();
    listed_files.extend(manifest_string_list(
        &manifest["legacy_verbatim_strip_files"],
        "legacy_verbatim_strip_files",
    ));
    let families = manifest["sibling_families"]
        .as_object()
        .expect("sibling_families must be a JSON object");
    for (fam_name, fam_spec) in families {
        let scope = fam_spec["search_scope"]
            .as_str()
            .unwrap_or_else(|| panic!("sibling_families.{fam_name}.search_scope must be a string"));
        let members = manifest_string_list(
            &fam_spec["members"],
            &format!("sibling_families.{fam_name}.members"),
        );
        assert!(!members.is_empty(), "sibling_families.{fam_name}.members must not be empty");
        if !scope.is_empty() {
            let clean_scope = scope.trim_end_matches('/');
            assert_ne!(
                clean_scope, "crates",
                "sibling_families.{fam_name}.search_scope must not be broad `crates`"
            );
            assert!(
                root.join(clean_scope).is_dir(),
                "sibling_families.{fam_name}.search_scope `{clean_scope}` must exist as a directory"
            );
            let prefix = format!("{clean_scope}/");
            for member in &members {
                assert!(
                    member.starts_with(&prefix),
                    "sibling_families.{fam_name} member `{member}` must live under search_scope `{prefix}`"
                );
            }
        }
        listed_files.extend(members);
    }
    let registries = manifest["tracked_registries"]
        .as_object()
        .expect("tracked_registries must be a JSON object");
    let consumers = manifest["registry_consumers"]
        .as_object()
        .expect("registry_consumers must be a JSON object");
    for (reg_name, reg_val) in registries {
        let members = manifest_string_list(reg_val, &format!("tracked_registries.{reg_name}"));
        assert!(
            !members.is_empty(),
            "tracked_registries.{reg_name} must not be empty"
        );
        listed_files.extend(members);
        let consumer_val = consumers
            .get(reg_name)
            .unwrap_or_else(|| panic!("registry_consumers missing key `{reg_name}`"));
        let consumer_list =
            manifest_string_list(consumer_val, &format!("registry_consumers.{reg_name}"));
        assert!(
            !consumer_list.is_empty(),
            "registry_consumers.{reg_name} must not be empty"
        );
        listed_files.extend(consumer_list);
    }
    for reg_name in consumers.keys() {
        assert!(
            registries.contains_key(reg_name),
            "registry_consumers has extra key `{reg_name}` not in tracked_registries"
        );
    }
    let directional = manifest["directional_wiring"]
        .as_object()
        .expect("directional_wiring must be a JSON object");
    for (trigger, targets) in directional {
        listed_files.push(trigger.clone());
        listed_files.extend(manifest_string_list(
            targets,
            &format!("directional_wiring.{trigger}"),
        ));
    }

    let missing_paths: Vec<String> = listed_files
        .into_iter()
        .filter(|rel| !root.join(rel).is_file())
        .collect();
    assert!(
        missing_paths.is_empty(),
        ".agents/wiring_manifest.json references non-existent paths: {missing_paths:?}"
    );

    let mut discovered_providers = BTreeSet::new();
    let mut discovered_tools = BTreeSet::new();
    let mut discovered_meta_tools = BTreeSet::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        if is_pure_test_module(&rel) {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable source");
        let views = extract_production_views(&src);
        if rel.starts_with("crates/mehh-ai/src/")
            && rel != "crates/mehh-ai/src/faux.rs"
            && !extract_trait_impl_types(&views.code_only, "LlmProvider").is_empty()
        {
            discovered_providers.insert(rel.clone());
        }
        if !extract_trait_impl_types(&views.code_only, "AgentTool").is_empty() {
            if rel.starts_with("crates/mehh-tools/src/") {
                discovered_tools.insert(rel.clone());
            } else {
                discovered_meta_tools.insert(rel.clone());
            }
        }
    }

    let manifest_providers: BTreeSet<String> = manifest_string_list(
        &manifest["sibling_families"]["ai_providers"]["members"],
        "sibling_families.ai_providers.members",
    )
    .into_iter()
    .collect();
    assert_eq!(
        discovered_providers, manifest_providers,
        "ai_providers in .agents/wiring_manifest.json drifted from `impl LlmProvider` files in crates/mehh-ai/src"
    );

    let mut discovered_backends = BTreeSet::new();
    let backend_dir = root.join("crates/mehh-sandbox/src/backend");
    for entry in fs::read_dir(&backend_dir).expect("sandbox backend dir must exist") {
        let p = entry.expect("dir entry readable").path();
        if p.is_file() && p.extension().is_some_and(|e| e == "rs") {
            let fname = p.file_name().and_then(|f| f.to_str()).unwrap_or_default();
            if fname != "mod.rs" && fname != "tests.rs" {
                discovered_backends.insert(format!("crates/mehh-sandbox/src/backend/{fname}"));
            }
        }
    }
    let manifest_backends: BTreeSet<String> = manifest_string_list(
        &manifest["sibling_families"]["sandbox_backends"]["members"],
        "sibling_families.sandbox_backends.members",
    )
    .into_iter()
    .collect();
    assert_eq!(
        discovered_backends, manifest_backends,
        "sandbox_backends in .agents/wiring_manifest.json drifted from crates/mehh-sandbox/src/backend/*.rs"
    );

    let manifest_tools: BTreeSet<String> = manifest_string_list(
        &manifest["tracked_registries"]["builtin_tools"],
        "tracked_registries.builtin_tools",
    )
    .into_iter()
    .collect();
    assert_eq!(
        discovered_tools, manifest_tools,
        "tracked_registries.builtin_tools in .agents/wiring_manifest.json drifted from `impl AgentTool` files in crates/mehh-tools/src"
    );

    let manifest_meta_tools: BTreeSet<String> = manifest_string_list(
        &manifest["tracked_registries"]["workspace_meta_tools"],
        "tracked_registries.workspace_meta_tools",
    )
    .into_iter()
    .collect();
    assert_eq!(
        discovered_meta_tools, manifest_meta_tools,
        "tracked_registries.workspace_meta_tools in .agents/wiring_manifest.json drifted from non-mehh-tools `impl AgentTool` files"
    );
}

#[test]
fn all_cli_args_fields_are_consumed_in_cli_runtime() {
    let root = workspace_root();
    let lib_src = fs::read_to_string(root.join("crates/mehh-cli/src/lib.rs")).expect("cli lib.rs");
    let main_src = fs::read_to_string(root.join("crates/mehh-cli/src/main.rs")).expect("cli main.rs");
    let boot_src = fs::read_to_string(root.join("crates/mehh-cli/src/bootstrap.rs")).expect("cli bootstrap.rs");

    let lib_code = extract_production_views(&lib_src).code_only;
    let fields = extract_pub_struct_fields(&lib_code, "CliArgs");
    assert!(
        fields.len() >= 40,
        "CliArgs parser sanity guard failed; extracted only {} fields: {fields:?}",
        fields.len()
    );

    let mut lib_outside_struct_and_validate = lib_code.as_bytes().to_vec();
    if let Some((s_start, s_end)) = extract_pub_struct_span(&lib_code, "CliArgs") {
        blank_range_preserving_newlines(&mut lib_outside_struct_and_validate, s_start, s_end);
    }
    if let Some((v_start, v_end)) = extract_fn_span(&lib_code, "pub fn validate(") {
        blank_range_preserving_newlines(&mut lib_outside_struct_and_validate, v_start, v_end);
    }
    let lib_rest = String::from_utf8(lib_outside_struct_and_validate).expect("valid UTF-8");

    let corpus = format!(
        "{}\n{}\n{}",
        extract_production_views(&main_src).code_only,
        extract_production_views(&boot_src).code_only,
        lib_rest
    );

    let unconsumed: Vec<&str> = fields
        .iter()
        .map(String::as_str)
        .filter(|field| !contains_receiver_field_access(&corpus, &["args", "cli_args", "self"], field))
        .collect();
    assert!(
        unconsumed.is_empty(),
        "CliArgs fields never consumed in CLI runtime (main/bootstrap/helpers): {unconsumed:?}"
    );
}

#[test]
fn all_settings_fields_are_merged_and_consumed_end_to_end() {
    let root = workspace_root();
    let settings_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/settings.rs")).expect("settings.rs");
    let settings_code = extract_production_views(&settings_src).code_only;

    let settings_fields = extract_pub_struct_fields(&settings_code, "Settings");
    let web_fields = extract_pub_struct_fields(&settings_code, "WebSettings");
    let sandbox_fields = extract_pub_struct_fields(&settings_code, "SandboxSettings");

    assert!(settings_fields.len() >= 10, "Settings fields parse sanity check failed: {settings_fields:?}");
    assert!(web_fields.len() >= 4, "WebSettings fields parse sanity check failed: {web_fields:?}");
    assert!(sandbox_fields.len() >= 5, "SandboxSettings fields parse sanity check failed: {sandbox_fields:?}");

    let merge_body = extract_fn_body(&settings_code, "pub fn merge(")
        .expect("SettingsManager::merge must exist");
    let merge_web_body = extract_fn_body(&settings_code, "fn merge_web_settings(")
        .expect("merge_web_settings must exist");
    let merge_sandbox_body = extract_fn_body(&settings_code, "fn merge_sandbox_settings(")
        .expect("merge_sandbox_settings must exist");
    let to_web_body = extract_fn_body(&settings_code, "pub fn to_web_config(")
        .expect("Settings::to_web_config must exist");
    let to_sandbox_body = extract_fn_body(&settings_code, "pub fn to_sandbox_config(")
        .expect("Settings::to_sandbox_config must exist");

    for (fn_name, sname, body) in [
        ("SettingsManager::merge", "Settings", merge_body),
        ("merge_web_settings", "WebSettings", merge_web_body),
        ("merge_sandbox_settings", "SandboxSettings", merge_sandbox_body),
    ] {
        let shorthand_lines = find_struct_update_shorthands(body, sname);
        assert!(
            shorthand_lines.is_empty(),
            "{fn_name} must construct `{sname}` fields explicitly without `..` shorthand (lines: {shorthand_lines:?})"
        );
    }

    let missing_in_merge: Vec<&str> = settings_fields
        .iter()
        .map(String::as_str)
        .filter(|f| !contains_ident_field_access(merge_body, f))
        .collect();
    assert!(
        missing_in_merge.is_empty(),
        "Settings fields dropped from SettingsManager::merge: {missing_in_merge:?}"
    );

    let missing_in_web_merge: Vec<&str> = web_fields
        .iter()
        .map(String::as_str)
        .filter(|f| !contains_ident_field_access(merge_web_body, f))
        .collect();
    assert!(
        missing_in_web_merge.is_empty(),
        "WebSettings fields dropped from merge_web_settings: {missing_in_web_merge:?}"
    );

    let missing_in_to_web: Vec<&str> = web_fields
        .iter()
        .map(String::as_str)
        .filter(|f| !contains_ident_field_access(to_web_body, f))
        .collect();
    assert!(
        missing_in_to_web.is_empty(),
        "WebSettings fields dropped from to_web_config: {missing_in_to_web:?}"
    );

    let missing_in_sb_merge: Vec<&str> = sandbox_fields
        .iter()
        .map(String::as_str)
        .filter(|f| !contains_ident_field_access(merge_sandbox_body, f))
        .collect();
    assert!(
        missing_in_sb_merge.is_empty(),
        "SandboxSettings fields dropped from merge_sandbox_settings: {missing_in_sb_merge:?}"
    );

    let missing_in_to_sb: Vec<&str> = sandbox_fields
        .iter()
        .map(String::as_str)
        .filter(|f| !contains_ident_field_access(to_sandbox_body, f))
        .collect();
    assert!(
        missing_in_to_sb.is_empty(),
        "SandboxSettings fields dropped from to_sandbox_config: {missing_in_to_sb:?}"
    );

    assert!(
        contains_ident_field_access(to_web_body, "web"),
        "Settings::to_web_config must read `self.web`"
    );
    assert!(
        contains_ident_field_access(to_sandbox_body, "sandbox"),
        "Settings::to_sandbox_config must read `self.sandbox`"
    );

    let mut agent_cli_corpus = String::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        if is_pure_test_module(&rel) || rel == "crates/mehh-coding-agent/src/settings.rs" {
            continue;
        }
        if !rel.starts_with("crates/mehh-coding-agent/src/") && !rel.starts_with("crates/mehh-cli/src/") {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable source");
        agent_cli_corpus.push_str(&extract_production_views(&src).code_only);
        agent_cli_corpus.push('\n');
    }

    assert!(
        contains_ident_token(&agent_cli_corpus, "to_web_config"),
        "Settings::to_web_config must be consumed in mehh-coding-agent / mehh-cli"
    );
    assert!(
        contains_ident_token(&agent_cli_corpus, "to_sandbox_config"),
        "Settings::to_sandbox_config must be consumed in mehh-coding-agent / mehh-cli"
    );

    let unconsumed_settings: Vec<String> = settings_fields
        .iter()
        .filter(|f| match f.as_str() {
            "web" => !contains_ident_token(&agent_cli_corpus, "to_web_config"),
            "sandbox" => {
                !contains_ident_token(&agent_cli_corpus, "to_sandbox_config")
                    && !contains_ident_field_access(&agent_cli_corpus, "sandbox")
            }
            other => !contains_ident_field_access(&agent_cli_corpus, other),
        })
        .map(|f| format!("Settings.{f}"))
        .collect();
    assert!(
        unconsumed_settings.is_empty(),
        "Settings fields never consumed outside settings.rs in mehh-coding-agent/mehh-cli: {unconsumed_settings:?}"
    );
}

#[test]
fn all_cli_override_structs_are_wired_between_bootstrap_and_session() {
    let root = workspace_root();
    let boot_src = fs::read_to_string(root.join("crates/mehh-cli/src/bootstrap.rs")).expect("bootstrap.rs");
    let as_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/agent_session/mod.rs"))
        .expect("agent_session/mod.rs");

    let boot_code = extract_production_views(&boot_src).code_only;
    let as_code = extract_production_views(&as_src).code_only;

    let session_fields = extract_pub_struct_fields(&as_code, "CliSessionOverrides");
    let sandbox_fields = extract_pub_struct_fields(&as_code, "CliSandboxOverrides");

    assert!(session_fields.len() >= 5, "CliSessionOverrides parse sanity guard failed: {session_fields:?}");
    assert!(sandbox_fields.len() >= 4, "CliSandboxOverrides parse sanity guard failed: {sandbox_fields:?}");

    let mut as_outside_defs = as_code.as_bytes().to_vec();
    for sname in ["CliSessionOverrides", "CliSandboxOverrides"] {
        if let Some((start, end)) = extract_pub_struct_span(&as_code, sname) {
            blank_range_preserving_newlines(&mut as_outside_defs, start, end);
        }
    }
    let as_rest = String::from_utf8(as_outside_defs).expect("valid UTF-8");

    let mut unwired = Vec::new();
    for (sname, fields, boot_receivers, as_receivers) in [
        (
            "CliSessionOverrides",
            session_fields,
            &["session_overrides", "cli_session_overrides"][..],
            &["cli_session_overrides", "overrides"][..],
        ),
        (
            "CliSandboxOverrides",
            sandbox_fields,
            &["cli_overrides", "sandbox_overrides", "cli_sandbox_overrides"][..],
            &["cli_sandbox_overrides", "overrides"][..],
        ),
    ] {
        for field in fields {
            let wired_in_boot = contains_receiver_field_access(&boot_code, boot_receivers, &field)
                || struct_literal_initializes_field(&boot_code, sname, &field);
            if !wired_in_boot {
                unwired.push(format!("{sname}.{field}: not initialized or set in mehh-cli/src/bootstrap.rs"));
            }
            if !contains_receiver_field_access(&as_rest, as_receivers, &field) {
                unwired.push(format!("{sname}.{field}: never read via `{as_receivers:?}.{field}` in agent_session/mod.rs"));
            }
        }
    }
    assert!(
        unwired.is_empty(),
        "CLI override struct fields not wired between bootstrap and AgentSession:\n{}",
        unwired.join("\n")
    );
}

#[test]
fn all_llm_providers_enforce_security_session_wiring_and_contract_tests() {
    let root = workspace_root();
    let as_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/agent_session/mod.rs"))
        .expect("agent_session/mod.rs");
    let as_code = extract_production_views(&as_src).code_only;
    let by_model_body = extract_fn_body(&as_code, "pub fn default_provider_for_model(")
        .expect("AgentSession::default_provider_for_model must exist");
    let by_name_body = extract_fn_body(&as_code, "fn default_provider_by_provider_name(")
        .expect("AgentSession::default_provider_by_provider_name must exist");
    let contracts_src = fs::read_to_string(root.join("crates/mehh-ai/tests/provider_contracts.rs"))
        .expect("crates/mehh-ai/tests/provider_contracts.rs must exist");
    let contracts_code = extract_production_views(&contracts_src).code_only;

    let mut providers = Vec::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        if !rel.starts_with("crates/mehh-ai/src/") || is_pure_test_module(&rel) {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable provider source");
        let code = extract_production_views(&src).code_only;
        for ty in extract_trait_impl_types(&code, "LlmProvider") {
            if ty != "FauxProvider" {
                providers.push((rel.clone(), ty, code.clone()));
            }
        }
    }

    assert!(
        providers.len() >= 3,
        "Expected at least 3 real LlmProvider impls, found {}: {:?}",
        providers.len(),
        providers.iter().map(|(r, t, _)| (r, t)).collect::<Vec<_>>()
    );

    let sse_driver_src = fs::read_to_string(root.join("crates/mehh-ai/src/sse_driver.rs"))
        .expect("crates/mehh-ai/src/sse_driver.rs must exist");
    let sse_driver_code = extract_production_views(&sse_driver_src).code_only;
    let stream_src = fs::read_to_string(root.join("crates/mehh-ai/src/stream.rs"))
        .expect("crates/mehh-ai/src/stream.rs must exist");
    let stream_code = extract_production_views(&stream_src).code_only;
    let sse_driver_validates_url = sse_driver_code.contains("fn spawn_sse_provider_stream")
        && sse_driver_code.contains("validate_provider_url(")
        && sse_driver_code.contains("collect_request_secrets(")
        && sse_driver_code.contains("emit_stream_error(")
        && sse_driver_code.contains("redact_stream_error(")
        && stream_code.contains("MAX_ERROR_BODY_CHARS");

    let mut violations = Vec::new();
    for (rel, ty, code) in providers {
        let validates_url = code.contains("validate_provider_url(")
            || (sse_driver_validates_url && code.contains("spawn_sse_provider_stream("));
        if !validates_url {
            violations.push(format!("{rel} ({ty}): missing `validate_provider_url(` check"));
        }
        if code.contains("unwrap_or(0) as usize") {
            violations.push(format!(
                "{rel} ({ty}): must use `parse_sse_index` instead of `.unwrap_or(0) as usize`"
            ));
        }
        if code.contains("insert_custom_headers(") {
            violations.push(format!(
                "{rel} ({ty}): must use `insert_custom_headers_protected` for SSE streaming"
            ));
        }
        if code.contains("redact_error_body_with_limit(") && code.contains(", 4096)") {
            violations.push(format!(
                "{rel} ({ty}): must use `MAX_ERROR_BODY_CHARS` instead of literal `4096`"
            ));
        }
        if !contains_ident_token(by_model_body, &ty) {
            violations.push(format!("{rel} ({ty}): missing from default_provider_for_model dispatch"));
        }
        if !contains_ident_token(by_name_body, &ty) {
            violations.push(format!("{rel} ({ty}): missing from default_provider_by_provider_name dispatch"));
        }
        if !contains_ident_token(&contracts_code, &ty) {
            violations.push(format!("{rel} ({ty}): missing from crates/mehh-ai/tests/provider_contracts.rs"));
        }
    }
    if sse_driver_code.contains("redact_error_body_with_limit(") && sse_driver_code.contains(", 4096)") {
        violations.push(
            "crates/mehh-ai/src/sse_driver.rs: must use `MAX_ERROR_BODY_CHARS` instead of literal `4096`"
                .to_string(),
        );
    }
    assert!(
        violations.is_empty(),
        "LlmProvider invariant violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn mehh_ai_has_no_duplicate_test_names_across_modules() {
    let root = workspace_root();
    let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut dupes = Vec::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        if !rel.starts_with("crates/mehh-ai/src/") {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable mehh-ai source");
        let lines: Vec<&str> = src.lines().collect();
        for i in 0..lines.len() {
            let trimmed = lines[i].trim();
            if trimmed == "#[test]" || trimmed == "#[tokio::test]" {
                for next in lines.iter().skip(i + 1).take(4) {
                    let nt = next.trim();
                    if let Some(rest) = nt.strip_prefix("async fn ").or_else(|| nt.strip_prefix("fn ")) {
                        if let Some(name) = rest.split('(').next().map(str::trim) {
                            if let Some(prev) = seen.insert(name.to_string(), rel.clone()) {
                                if prev != rel {
                                    dupes.push(format!("{name}: {prev} and {rel}"));
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }
    }
    assert!(
        dupes.is_empty(),
        "Duplicate test names across mehh-ai modules:\n{}",
        dupes.join("\n")
    );
}

#[test]
fn all_builtin_tools_are_wired_and_session_runtime_options_stay_exhaustive() {
    let root = workspace_root();
    let tools_lib_src =
        fs::read_to_string(root.join("crates/mehh-tools/src/lib.rs")).expect("mehh-tools/src/lib.rs");
    let tools_lib_views = extract_production_views(&tools_lib_src);
    let select_body = extract_fn_body(
        &tools_lib_views.code_only,
        "pub fn select_coding_tools_with_options(",
    )
    .expect("select_coding_tools_with_options must exist in mehh-tools/src/lib.rs");

    let all_names_start = tools_lib_views
        .comment_free
        .find("const ALL_TOOL_NAMES")
        .expect("ALL_TOOL_NAMES must exist in mehh-tools/src/lib.rs");
    let all_names_after_eq = tools_lib_views.comment_free[all_names_start..]
        .find('=')
        .map(|off| all_names_start + off + 1)
        .expect("ALL_TOOL_NAMES initializer");
    let all_names_open = tools_lib_views.comment_free[all_names_after_eq..]
        .find('[')
        .map(|off| all_names_after_eq + off)
        .expect("ALL_TOOL_NAMES opening bracket");
    let all_names_close = tools_lib_views.comment_free[all_names_open..]
        .find(']')
        .map(|off| all_names_open + off)
        .expect("ALL_TOOL_NAMES closing bracket");
    let all_tool_names_count = tools_lib_views.comment_free[all_names_open + 1..all_names_close]
        .bytes()
        .filter(|&b| b == b'"')
        .count()
        / 2;

    let mut tools = Vec::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        if !rel.starts_with("crates/mehh-tools/src/") || is_pure_test_module(&rel) {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable tool source");
        let code = extract_production_views(&src).code_only;
        for ty in extract_trait_impl_types(&code, "AgentTool") {
            tools.push((rel.clone(), ty));
        }
    }

    assert!(
        tools.len() >= 13,
        "Expected at least 13 AgentTool impls in mehh-tools, found {}: {tools:?}",
        tools.len()
    );
    assert_eq!(
        all_tool_names_count,
        tools.len(),
        "ALL_TOOL_NAMES count ({all_tool_names_count}) drifted from discovered AgentTool count ({})",
        tools.len()
    );

    let missing_tools: Vec<String> = tools
        .into_iter()
        .filter(|(_, ty)| !contains_ident_token(select_body, ty))
        .map(|(rel, ty)| format!("{rel} ({ty})"))
        .collect();
    assert!(
        missing_tools.is_empty(),
        "AgentTool implementations missing from select_coding_tools_with_options: {missing_tools:?}"
    );

    let as_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/agent_session/mod.rs"))
        .expect("agent_session/mod.rs");
    let as_code = extract_production_views(&as_src).code_only;
    let shorthand_lines = find_struct_update_shorthands(&as_code, "ToolRuntimeOptions");
    assert!(
        shorthand_lines.is_empty(),
        "agent_session/mod.rs must construct ToolRuntimeOptions exhaustively without `..Default::default()` (lines: {shorthand_lines:?})"
    );
}

#[test]
fn helpers_extract_struct_fields_and_catch_unwired_fields() {
    let sample = r#"
pub struct CliArgs {
    #[arg(long = "trust")]
    pub trust: bool,
    // pub commented_out: bool,
    #[arg(long = "ghost-flag")]
    pub ghost_flag: Option<String>,
}

#[cfg(test)]
mod tests {
    pub struct CliArgs {
        pub test_only: bool,
    }
}

fn consume(args: &CliArgs) -> bool {
    let trusted = true;
    let _ = trusted;
    false
}
"#;
    let code = extract_production_views(sample).code_only;
    let fields = extract_pub_struct_fields(&code, "CliArgs");
    assert_eq!(fields, vec!["trust".to_string(), "ghost_flag".to_string()]);
    assert!(!contains_ident_field_access(&code, "trust"), ".trusted must not satisfy .trust");
    assert!(!contains_ident_field_access(&code, "ghost_flag"));

    let with_real_access = "fn f(a: &CliArgs) -> bool { a.trust }";
    assert!(contains_ident_field_access(with_real_access, "trust"));

    let shorthand_sample = r#"
fn build(s: &str, opts: ToolRuntimeOptions) -> ToolRuntimeOptions {
    let _slice = &s[..4];
    let ToolRuntimeOptions { web, .. } = opts;
    ToolRuntimeOptions {
        web,
        ..Default::default()
    }
}
"#;
    assert_eq!(find_struct_update_shorthands(shorthand_sample, "ToolRuntimeOptions").len(), 1);

    // 1. Escaped '\'' char literals, multi-byte UTF-8 char literals, [u8; 4] inside #[cfg(test)],
    //    #[cfg(test)] struct fields, and nested cfg(all(...)) must be parsed accurately.
    let tricky_src = r#"
fn lex_chars() -> [char; 3] {
    ['\'', '"', '—']
}
struct WithTestField {
    keep: u8,
    #[cfg(test)]
    test_field: u8,
}
#[cfg(all(not(windows), all(test, unix)))]
fn test_helper() -> [u8; 4] {
    let _ = ParsedCommand::parse("x");
    [0; 4]
}
"#;
    let tricky_views = extract_production_views(tricky_src);
    assert!(
        !tricky_views.code_only.contains("test_field"),
        "#[cfg(test)] struct field should be stripped"
    );
    assert!(
        tricky_views.code_only.contains("keep: u8"),
        "preceding production struct field must remain after #[cfg(test)] field stripping"
    );
    assert!(
        !tricky_views.code_only.contains("ParsedCommand::parse"),
        "nested cfg(all(...)) fn returning [u8; 4] must be stripped cleanly"
    );

    // 2. Method calls and unrelated receivers must NOT satisfy field checks.
    let method_only = "fn f(t: &Tool, other: &Other) { let _ = t.name(); let _ = other.policy; }";
    assert!(!contains_ident_field_access(method_only, "name"));
    assert!(!contains_receiver_field_access(method_only, &["args", "cli_overrides"], "policy"));
    assert!(contains_receiver_field_access("fn f(args: &CliArgs) -> bool { args.trust }", &["args"], "trust"));

    // 3. Qualified, leading `::`, Fn() -> usize, and generic trait impls must still be discovered.
    let generic_impl = r#"
impl<F: Fn() -> usize> ::mehh_agent::AgentTool for sub::CustomTool<F> {
    fn name(&self) -> &str { "custom" }
}
"#;
    assert_eq!(extract_trait_impl_types(generic_impl, "AgentTool"), vec!["CustomTool".to_string()]);

    // 4. Multi-line `use mehh_execpolicy::{ ... }` imports and raw-string verbatim strips are caught.
    let multiline_import = r##"
use mehh_execpolicy::{
    ShellDialect,
    check_prefix,
};
fn f(s: &str) { let _ = s.strip_prefix(r#"\\?\"#); }
"##;
    assert!(
        find_execpolicy_dialect_violations("crates/mehh-coding-agent/src/foo.rs", multiline_import)
            .iter()
            .any(|msg| msg.contains("check_prefix")),
        "multi-line check_prefix import must be caught"
    );
    assert_eq!(find_verbatim_strip_in_prod(multiline_import).len(), 1);

    // 5. Path-qualified return types like `-> mehh_tools::ToolRuntimeOptions { let _ = 0..5; }` must NOT false-positive.
    let qualified_return_fn = r#"
pub fn tool_runtime_options() -> mehh_tools::ToolRuntimeOptions {
    let _slice = 0..5;
    ToolRuntimeOptions { web, undo_store, path_policy, sandbox_config, sandbox_explicit_network_off }
}
"#;
    assert!(
        find_struct_update_shorthands(qualified_return_fn, "ToolRuntimeOptions").is_empty(),
        "path-qualified return type function body must not be treated as struct literal"
    );

    // 6. `#[cfg(test)] let ... = if ... { ... } else { ... };` must strip the whole `let` statement.
    let cfg_test_let = r#"
#[cfg(test)]
let _x = if true { 1 } else { ParsedCommand::parse("x") };
"#;
    assert!(!extract_production_views(cfg_test_let).code_only.contains("ParsedCommand"));

    // 7. New anti-drift AST/token parsers catch missing read_only, missing match arms, and missing enum variants.
    let trait_sample = r#"
impl AgentTool for GoodTool {
    fn name(&self) -> &str { "good" }
    fn is_read_only(&self) -> Option<bool> { Some(true) }
}
impl AgentTool for LazyTool {
    fn name(&self) -> &str { "lazy" }
}
"#;
    let trait_views = extract_production_views(trait_sample);
    let impl_bodies = extract_impl_trait_bodies(&trait_views.code_only, &trait_views.comment_free, "AgentTool");
    assert_eq!(impl_bodies.len(), 2);
    assert!(impl_bodies[0].1.contains("fn is_read_only("));
    assert!(!impl_bodies[1].1.contains("fn is_read_only("));

    let match_sample = r#"
{
    "/help" => SlashCommandOutcome::Handled,
    "/exit" | "/quit" => { let _ = "ignored_inside_body"; SlashCommandOutcome::Quit }
    "/guard" if flag == "not_a_cmd" => {}
    "/expr" => if cond { a(); } else if s == "not_a_cmd" { b(); },
    r"/raw" => {},
    _ => SlashCommandOutcome::NotACommand,
}
"#;
    let match_views = extract_production_views(match_sample);
    let match_open = match_views.code_only.find('{').unwrap();
    let match_close = extract_brace_span(&match_views.code_only, match_open).unwrap().1;
    let arms = extract_match_arm_string_literals(
        &match_views.code_only[match_open..=match_close],
        &match_views.comment_free[match_open..=match_close],
    );
    assert_eq!(
        arms,
        ["/help", "/exit", "/quit", "/guard", "/expr", "/raw"]
            .into_iter()
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
    );

    let enum_sample = r#"
pub enum ProviderId {
    #[allow(dead_code)]
    Alpha,
    Beta(u8),
    Gamma { x: i32 },
}
"#;
    let enum_views = extract_production_views(enum_sample);
    assert_eq!(
        extract_pub_enum_variants(&enum_views.code_only, "ProviderId"),
        vec!["Alpha".to_string(), "Beta".to_string(), "Gamma".to_string()]
    );
}

#[test]
fn all_workspace_agent_tools_declare_explicit_read_only_and_mcp_strip_stays_in_sync() {
    let root = workspace_root();
    let mut total_impls = 0usize;
    let mut missing_read_only = Vec::new();
    let mut mcp_static_tool_names = BTreeSet::new();

    for (rel, abs) in collect_crate_rs_files(&root) {
        if is_pure_test_module(&rel) {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable source");
        let views = extract_production_views(&src);
        for (ty, body_code, body_cf) in
            extract_impl_trait_bodies(&views.code_only, &views.comment_free, "AgentTool")
        {
            total_impls += 1;
            if !body_code.contains("fn is_read_only(") {
                missing_read_only.push(format!("{rel} ({ty})"));
            }
            if rel == "crates/mehh-mcp/src/tool_adapter.rs" {
                if let Some((fn_start, fn_end)) = extract_fn_span(&body_code, "fn name(") {
                    for lit in extract_string_literals(&body_cf[fn_start..fn_end]) {
                        mcp_static_tool_names.insert(lit);
                    }
                }
            }
        }
    }

    assert!(
        total_impls >= 22,
        "Expected >= 22 workspace AgentTool impls, found {total_impls}"
    );
    assert!(
        missing_read_only.is_empty(),
        "AgentTool impls omitting explicit `fn is_read_only(`:\n{}",
        missing_read_only.join("\n")
    );
    assert!(
        mcp_static_tool_names.len() >= 3,
        "Expected >= 3 static MCP resource tool names in tool_adapter.rs, found: {mcp_static_tool_names:?}"
    );

    let session_tools_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/agent_session/tools.rs"))
            .expect("agent_session/tools.rs readable");
    let session_tools_views = extract_production_views(&session_tools_src);
    let strip_start = session_tools_views
        .comment_free
        .find("fn strip_mcp_tools(")
        .expect("strip_mcp_tools must exist in agent_session/tools.rs");
    let strip_open = session_tools_views.code_only[strip_start..]
        .find('{')
        .map(|o| strip_start + o)
        .expect("strip_mcp_tools body");
    let strip_close = extract_brace_span(&session_tools_views.code_only, strip_open)
        .expect("strip_mcp_tools brace span")
        .1;
    let strip_literals: BTreeSet<String> =
        extract_string_literals(&session_tools_views.comment_free[strip_open..=strip_close])
            .into_iter()
            .collect();

    for expected in mcp_static_tool_names
        .iter()
        .map(String::as_str)
        .chain(["mcp__", "tool_search", "call_deferred_tool"])
    {
        assert!(
            strip_literals.contains(expected),
            "strip_mcp_tools in agent_session/tools.rs missing `{expected}` (has: {strip_literals:?})"
        );
    }

    // Clearing deferred MCP tools must only clear `deferred_mcp_tools` and rebuild
    // unified exposure so deferred builtin tools are never lost on MCP clear/resync.
    let clear_start = session_tools_views
        .comment_free
        .find("fn clear_deferred_mcp_tools(")
        .expect("clear_deferred_mcp_tools must exist in agent_session/tools.rs");
    let clear_open = session_tools_views.code_only[clear_start..]
        .find('{')
        .map(|o| clear_start + o)
        .expect("clear_deferred_mcp_tools body");
    let clear_close = extract_brace_span(&session_tools_views.code_only, clear_open)
        .expect("clear_deferred_mcp_tools brace span")
        .1;
    let clear_body = &session_tools_views.code_only[clear_open..=clear_close];
    assert!(
        clear_body.contains("self.deferred_mcp_tools.clear()"),
        "clear_deferred_mcp_tools must clear only deferred_mcp_tools"
    );
    assert!(
        clear_body.contains("self.rebuild_tool_exposure()"),
        "clear_deferred_mcp_tools must delegate to rebuild_tool_exposure()"
    );
    assert!(
        !clear_body.contains("self.deferred_catalog = None"),
        "clear_deferred_mcp_tools must not drop deferred_catalog directly (would lose deferred builtins)"
    );
    assert!(
        !clear_body.contains("deferred_builtin_tools"),
        "clear_deferred_mcp_tools must never mutate deferred_builtin_tools"
    );

    // apply_mcp_tools must filter visible_mcp through both parent and subagent filters
    // before extending subagent_child_tools, and all filter sites must share allowed_by_tool_filter.
    let apply_body = extract_fn_body(&session_tools_views.code_only, "fn apply_mcp_tools(")
        .expect("apply_mcp_tools must exist in agent_session/tools.rs");
    assert!(
        apply_body.contains("allowed_by_tool_filter(parent_filter")
            && apply_body.contains("allowed_by_tool_filter(sub_filter"),
        "apply_mcp_tools must filter visible_mcp against both tool_reload_filter and subagent_reload_filter"
    );
    assert!(
        !session_tools_views.code_only.contains("mcp_allowed_by_filter"),
        "mcp_allowed_by_filter duplicate must stay removed in favor of allowed_by_tool_filter"
    );
    assert!(
        session_tools_views.code_only.matches("allowed_by_tool_filter(").count() >= 6,
        "allowed_by_tool_filter must be defined once and used across apply_mcp_tools (x2), rebuild_tool_exposure_inner, and allowed_tools_for_subagent"
    );

    // Rebuilding child shell tools without spill_registry must fail closed (never keep parent tool on Err).
    let build_body = extract_fn_body(&session_tools_views.code_only, "fn build_subagent_tool(")
        .expect("build_subagent_tool must exist in agent_session/tools.rs");
    assert!(
        build_body.contains("retain_mut(") && build_body.contains("is_shell_tool("),
        "build_subagent_tool must drop shell tools that fail to rebuild without parent spill_registry"
    );
}

#[test]
fn interactive_slash_commands_and_settings_keys_stay_in_lockstep() {
    let root = workspace_root();

    // 1. BUILTIN_SLASH_COMMANDS <-> handle_slash_command match arms
    let cmd_mod_src = fs::read_to_string(
        root.join("crates/mehh-coding-agent/src/interactive/commands/mod.rs"),
    )
    .expect("interactive/commands/mod.rs readable");
    let cmd_views = extract_production_views(&cmd_mod_src);
    let list_start = cmd_views
        .comment_free
        .find("const BUILTIN_SLASH_COMMANDS")
        .expect("BUILTIN_SLASH_COMMANDS must exist");
    let list_eq = cmd_views.code_only[list_start..]
        .find('=')
        .map(|o| list_start + o + 1)
        .expect("BUILTIN_SLASH_COMMANDS =");
    let list_open = cmd_views.code_only[list_eq..]
        .find('[')
        .map(|o| list_eq + o)
        .expect("BUILTIN_SLASH_COMMANDS [");
    let list_close = skip_balanced_delims(cmd_views.code_only.as_bytes(), list_open, b'[', b']');
    let list_cf_slice = &cmd_views.comment_free[list_open..list_close];
    let mut builtin_cmds = BTreeSet::new();
    let list_bytes = &cmd_views.code_only.as_bytes()[list_open..list_close];
    let mut pos = 0usize;
    while pos < list_bytes.len() {
        if list_bytes[pos] == b'(' {
            let end = skip_balanced_delims(list_bytes, pos, b'(', b')');
            let lits = extract_string_literals(&list_cf_slice[pos..end]);
            if let Some(cmd_name) = lits.first() {
                assert!(
                    cmd_name.starts_with('/'),
                    "unexpected BUILTIN_SLASH_COMMANDS entry `{cmd_name}`"
                );
                assert!(
                    builtin_cmds.insert(cmd_name.clone()),
                    "duplicate BUILTIN_SLASH_COMMANDS entry `{cmd_name}`"
                );
            }
            pos = end;
        } else {
            pos += 1;
        }
    }
    assert!(
        builtin_cmds.len() >= 30,
        "Expected >= 30 BUILTIN_SLASH_COMMANDS, found {}",
        builtin_cmds.len()
    );

    let handle_start = cmd_views
        .code_only
        .find("pub async fn handle_slash_command(")
        .expect("handle_slash_command must exist");
    let match_rel = cmd_views.code_only[handle_start..]
        .find("match cmd.to_ascii_lowercase().as_str()")
        .expect("match cmd.to_ascii_lowercase().as_str() in handle_slash_command");
    let match_open = cmd_views.code_only[handle_start + match_rel..]
        .find('{')
        .map(|o| handle_start + match_rel + o)
        .expect("match open brace");
    let match_close = extract_brace_span(&cmd_views.code_only, match_open)
        .expect("match brace span")
        .1;
    let handled_cmds = extract_match_arm_string_literals(
        &cmd_views.code_only[match_open..=match_close],
        &cmd_views.comment_free[match_open..=match_close],
    );
    assert_eq!(
        builtin_cmds, handled_cmds,
        "BUILTIN_SLASH_COMMANDS drifted from handle_slash_command match arms"
    );

    // 2. SettingId <-> SETTING_SPECS <-> 5 exhaustive matchers + autocomplete table delegation
    let settings_ui_src = fs::read_to_string(
        root.join("crates/mehh-coding-agent/src/interactive/commands/settings_ui.rs"),
    )
    .expect("settings_ui.rs readable");
    let settings_ui_views = extract_production_views(&settings_ui_src);
    let ac_src = fs::read_to_string(
        root.join("crates/mehh-coding-agent/src/interactive/commands/autocomplete.rs"),
    )
    .expect("autocomplete.rs readable");
    let ac_views = extract_production_views(&ac_src);

    let setting_ids: BTreeSet<String> =
        extract_pub_enum_variants(&settings_ui_views.code_only, "SettingId")
            .into_iter()
            .collect();
    assert!(
        setting_ids.len() >= 10,
        "Expected >= 10 SettingId variants, found {}: {setting_ids:?}",
        setting_ids.len()
    );

    let specs_decl = settings_ui_views
        .code_only
        .find("pub(super) const SETTING_SPECS")
        .expect("SETTING_SPECS const must exist");
    let specs_eq = settings_ui_views.code_only[specs_decl..]
        .find('=')
        .map(|o| specs_decl + o)
        .expect("SETTING_SPECS initializer =");
    let specs_arr_open = settings_ui_views.code_only[specs_eq..]
        .find('[')
        .map(|o| specs_eq + o)
        .expect("SETTING_SPECS array [");
    let specs_arr_close = skip_balanced_delims(
        settings_ui_views.code_only.as_bytes(),
        specs_arr_open,
        b'[',
        b']',
    );
    let mut spec_ids = BTreeSet::new();
    let mut spec_keys = BTreeSet::new();
    let mut spec_cursor = specs_arr_open;
    while let Some(rel) = settings_ui_views.code_only[spec_cursor..specs_arr_close].find("SettingSpec") {
        let after_name = spec_cursor + rel + "SettingSpec".len();
        let entry_open = skip_ascii_ws(settings_ui_views.code_only.as_bytes(), after_name);
        if settings_ui_views.code_only.as_bytes().get(entry_open).copied() != Some(b'{') {
            spec_cursor = after_name;
            continue;
        }
        let (_, entry_close) = extract_brace_span(&settings_ui_views.code_only, entry_open)
            .expect("SettingSpec entry span");
        let entry_code = &settings_ui_views.code_only[entry_open..=entry_close];
        let entry_cf = &settings_ui_views.comment_free[entry_open..=entry_close];

        let id_pos = entry_code
            .find("SettingId::")
            .expect("SettingSpec entry missing SettingId:: variant");
        let v_start = id_pos + "SettingId::".len();
        let v_bytes = entry_code.as_bytes();
        let mut v_end = v_start;
        while v_end < v_bytes.len() && is_ident_byte(v_bytes[v_end]) {
            v_end += 1;
        }
        let variant = entry_code[v_start..v_end].to_string();
        assert!(
            spec_ids.insert(variant.clone()),
            "duplicate SettingId::{variant} in SETTING_SPECS"
        );

        let key_pos = entry_code
            .find("key:")
            .expect("SettingSpec entry missing key field");
        let key_lit = extract_string_literals(&entry_cf[key_pos..])
            .into_iter()
            .next()
            .expect("SettingSpec key literal");
        assert!(
            spec_keys.insert(key_lit.clone()),
            "duplicate key '{key_lit}' in SETTING_SPECS"
        );

        spec_cursor = entry_close + 1;
    }
    assert_eq!(
        spec_ids, setting_ids,
        "SETTING_SPECS entries drifted from SettingId enum variants"
    );
    assert_eq!(
        spec_keys.len(),
        spec_ids.len(),
        "SETTING_SPECS keys count mismatch"
    );
    assert!(
        spec_keys.len() >= 10,
        "Expected >= 10 unique keys in SETTING_SPECS, got {}",
        spec_keys.len()
    );

    let canon_body = extract_fn_body(&settings_ui_views.code_only, "pub(super) fn canonical_setting_key(")
        .expect("canonical_setting_key body");
    assert!(
        canon_body.contains("find_setting_spec") || canon_body.contains("SETTING_SPECS"),
        "canonical_setting_key must delegate to find_setting_spec / SETTING_SPECS"
    );

    let sk_body = extract_fn_body(&ac_views.code_only, "fn settings_key_autocomplete_items(")
        .expect("settings_key_autocomplete_items body");
    assert!(
        sk_body.contains("SETTING_SPECS"),
        "settings_key_autocomplete_items must iterate SETTING_SPECS"
    );

    let (ct_start, ct_end) = extract_fn_span(&settings_ui_views.code_only, "pub fn copy_toggle(")
        .expect("copy_toggle span");
    let ct_cf_lits: BTreeSet<String> =
        extract_string_literals(&settings_ui_views.comment_free[ct_start..ct_end])
            .into_iter()
            .collect();
    for required_non_ui in ["default_provider", "default_model"] {
        assert!(
            ct_cf_lits.contains(required_non_ui),
            "settings_ui::copy_toggle must retain '{required_non_ui}'"
        );
    }

    for (label, views, sig) in [
        ("settings_ui::copy_toggle", &settings_ui_views, "pub fn copy_toggle("),
        (
            "settings_ui::build_settings_list_with_themes",
            &settings_ui_views,
            "fn build_settings_list_with_themes(",
        ),
        (
            "settings_ui::apply_setting_cycle_dir",
            &settings_ui_views,
            "fn apply_setting_cycle_dir(",
        ),
        (
            "settings_ui::apply_setting_value",
            &settings_ui_views,
            "async fn apply_setting_value(",
        ),
        (
            "autocomplete::settings_value_autocomplete_items_cached",
            &ac_views,
            "fn settings_value_autocomplete_items_cached(",
        ),
    ] {
        let (fn_start, fn_end) = extract_fn_span(&views.code_only, sig)
            .unwrap_or_else(|| panic!("missing or unclosed `{sig}`"));
        let fn_code = &views.code_only[fn_start..fn_end];
        let match_pos = fn_code
            .find("match spec.id")
            .unwrap_or_else(|| panic!("{label} must dispatch exhaustively via `match spec.id`"));
        let open_brace = fn_code[match_pos..]
            .find('{')
            .map(|o| match_pos + o)
            .unwrap_or_else(|| panic!("{label} `match spec.id` missing brace"));
        let (_, close_brace) = extract_brace_span(fn_code, open_brace)
            .unwrap_or_else(|| panic!("{label} `match spec.id` unclosed"));
        let match_block = &fn_code[open_brace..=close_brace];
        for v in &setting_ids {
            let needle = format!("SettingId::{v}");
            let mut pos = 0usize;
            let mut found = false;
            while let Some(rel) = match_block[pos..].find(&needle) {
                let end_idx = pos + rel + needle.len();
                let next_is_ident = match_block
                    .as_bytes()
                    .get(end_idx)
                    .is_some_and(|b| is_ident_byte(*b));
                if !next_is_ident {
                    found = true;
                    break;
                }
                pos = end_idx;
            }
            assert!(
                found,
                "{label} `match spec.id` missing arm for SettingId::{v}"
            );
        }
    }
}

#[test]
fn subagent_tool_fields_are_forwarded_and_constructed_from_single_source() {
    let root = workspace_root();
    let sub_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/subagent/mod.rs"))
        .expect("subagent/mod.rs readable");
    let sub_views = extract_production_views(&sub_src);

    let sub_fields = extract_pub_struct_fields(&sub_views.code_only, "SubagentTool");
    assert!(
        sub_fields.len() >= 18,
        "SubagentTool field extraction sanity check failed: {sub_fields:?}"
    );

    let clone_body = extract_fn_body(&sub_views.code_only, "fn clone_for_child(")
        .expect("SubagentTool::clone_for_child must exist");
    for sname in ["Self", "SubagentTool"] {
        let shorthands = find_struct_update_shorthands(clone_body, sname);
        assert!(
            shorthands.is_empty(),
            "clone_for_child must forward all fields without `{sname} {{ .. }}` shorthand"
        );
    }
    let missing_in_clone: Vec<&str> = sub_fields
        .iter()
        .map(String::as_str)
        .filter(|f| !contains_ident_token(clone_body, f))
        .collect();
    assert!(
        missing_in_clone.is_empty(),
        "SubagentTool::clone_for_child dropped field(s): {missing_in_clone:?}"
    );

    // Single production SubagentTool::new call site
    let mut new_sites = Vec::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        if is_pure_test_module(&rel) {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable source");
        let code = extract_production_views(&src).code_only;
        if contains_ident_token(&code, "SubagentTool") && code.contains("SubagentTool::new(") {
            new_sites.push(rel);
        }
    }
    assert_eq!(
        new_sites,
        vec!["crates/mehh-coding-agent/src/agent_session/tools.rs".to_string()],
        "SubagentTool::new must only be called from agent_session/tools.rs::build_subagent_tool"
    );

    // Every session-relevant `pub fn with_*` builder must be wired in build_subagent_tool
    let mut with_builders = BTreeSet::new();
    let mut from = 0usize;
    while let Some(rel) = sub_views.code_only[from..].find("pub fn with_") {
        let start = from + rel + "pub fn ".len();
        let mut end = start;
        let bytes = sub_views.code_only.as_bytes();
        while end < bytes.len() && is_ident_byte(bytes[end]) {
            end += 1;
        }
        with_builders.insert(sub_views.code_only[start..end].to_string());
        from = end;
    }
    let tools_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/agent_session/tools.rs"))
        .expect("agent_session/tools.rs readable");
    let tools_code = extract_production_views(&tools_src).code_only;
    let build_body = extract_fn_body(&tools_code, "fn build_subagent_tool(")
        .expect("AgentSession::build_subagent_tool must exist");
    assert_eq!(
        tools_code.matches("SubagentTool::new(").count(),
        1,
        "agent_session/tools.rs must contain exactly one SubagentTool::new( call site"
    );
    assert!(
        build_body.contains("SubagentTool::new("),
        "SubagentTool::new( must live inside AgentSession::build_subagent_tool"
    );

    let non_session_overrides = ["with_timeout", "with_approval_handler"];
    let missing_builders: Vec<String> = with_builders
        .into_iter()
        .filter(|b| !non_session_overrides.contains(&b.as_str()))
        .filter(|b| !contains_ident_token(build_body, b))
        .collect();
    assert!(
        missing_builders.is_empty(),
        "SubagentTool builder(s) missing in AgentSession::build_subagent_tool: {missing_builders:?}"
    );

    // Subagent L1 authority & deferred batch key invariants.
    let runner_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/subagent/runner.rs"))
            .expect("subagent/runner.rs readable");
    let runner_code = extract_production_views(&runner_src).code_only;
    let resolve_body = extract_fn_body(&runner_code, "fn resolve_child_turn_policy(")
        .expect("SubagentTool::resolve_child_turn_policy must exist");
    assert!(
        resolve_body.contains("resolve_turn_policy_for_role(")
            && resolve_body.contains("l1_ceiling(")
            && resolve_body.contains("model.tier"),
        "resolve_child_turn_policy must preserve pre-merge GlobalL1Authority and clamp on child model.tier"
    );
    assert!(
        runner_code.matches("resolve_child_turn_policy(").count() >= 2,
        "both child startup and prepare_next_turn hook must share resolve_child_turn_policy"
    );
    assert!(
        runner_code.contains("TurnModifiedFiles::with_catalog(")
            && !runner_code.contains("TurnModifiedFiles::default()"),
        "subagent/runner.rs must construct TurnModifiedFiles::with_catalog(self.deferred_catalog.clone())"
    );
    let hooks_body = extract_fn_body(&runner_code, "fn wire_child_hooks(")
        .expect("SubagentTool::wire_child_hooks must exist");
    assert!(
        hooks_body.contains("|| coding"),
        "coding subagents must attach completion gate hooks independently of auto_verify"
    );
    let apply_target_body = extract_fn_body(&runner_code, "fn apply_lead_worker_target(")
        .expect("SubagentTool::apply_lead_worker_target must exist");
    assert!(
        apply_target_body.contains("resolve_child_turn_policy("),
        "apply_lead_worker_target (rescue path) must refresh turn_policy via resolve_child_turn_policy"
    );
    let build_cfg_body = extract_fn_body(&runner_code, "fn build_child_loop_config(")
        .expect("SubagentTool::build_child_loop_config must exist");
    assert!(
        build_cfg_body.contains("should_use_worker("),
        "build_child_loop_config must compute is_worker_role dynamically from lead_worker.should_use_worker()"
    );
    let prep_hook_body = extract_fn_body(&runner_code, "fn build_prepare_next_turn_hook(")
        .expect("SubagentTool::build_prepare_next_turn_hook must exist");
    assert!(
        prep_hook_body.contains("should_use_worker("),
        "build_prepare_next_turn_hook must pass dynamic m.should_use_worker() instead of a frozen flag"
    );
    let session_mod_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/agent_session/mod.rs"))
            .expect("agent_session/mod.rs readable");
    let session_mod_code = extract_production_views(&session_mod_src).code_only;
    let set_av_body = extract_fn_body(&session_mod_code, "pub fn set_auto_verify_explicit(")
        .expect("set_auto_verify_explicit must exist");
    assert!(
        set_av_body.contains("self.refresh_subagent_tool()"),
        "set_auto_verify_explicit must refresh the attached SubagentTool"
    );
}

#[test]
fn no_unscoped_model_registry_load_default() {
    let root = workspace_root();

    // No unscoped ModelRegistry::load_default( outside models_config.rs
    let mut unscoped = Vec::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        if is_pure_test_module(&rel) || rel == "crates/mehh-coding-agent/src/models_config.rs" {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable source");
        let code = extract_production_views(&src).code_only;
        if code.contains("ModelRegistry::load_default(") {
            unscoped.push(rel);
        }
    }
    assert!(
        unscoped.is_empty(),
        "Unscoped ModelRegistry::load_default( calls outside models_config.rs: {unscoped:?}"
    );
}

#[test]
fn web_provider_id_registry_stays_exhaustive_across_web_engine() {
    let root = workspace_root();
    let types_src = fs::read_to_string(root.join("crates/mehh-tools/src/web/types.rs"))
        .expect("web/types.rs readable");
    let types_code = extract_production_views(&types_src).code_only;
    let mut variants = extract_pub_enum_variants(&types_code, "WebProviderChoice");
    variants.sort();
    assert_eq!(
        variants,
        vec!["Disabled".to_string(), "Mehhsearch".to_string()],
        "WebProviderChoice must contain exactly {{Mehhsearch, Disabled}}"
    );

    let settings_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/settings.rs"))
        .expect("settings.rs readable");
    let settings_views = extract_production_views(&settings_src);
    let enum_start = settings_views
        .code_only
        .find("pub enum WebProviderSetting")
        .expect("settings.rs must define pub enum WebProviderSetting");
    let open_rel = settings_views.code_only[enum_start..]
        .find('{')
        .expect("WebProviderSetting enum opening brace");
    let (open_idx, close_idx) = extract_brace_span(&settings_views.code_only, enum_start + open_rel)
        .expect("WebProviderSetting enum closing brace");
    let web_provider_enum_src = &settings_views.comment_free[open_idx..=close_idx];
    for alias in [
        "\"auto\"",
        "\"mehh\"",
        "\"exa\"",
        "\"parallel\"",
        "\"firecrawl\"",
        "\"tavily\"",
        "\"tinyfish\"",
        "\"keenable\"",
    ] {
        assert!(
            web_provider_enum_src.contains(alias),
            "WebProviderSetting enum missing legacy alias {alias}"
        );
    }

    for required in [
        "crates/mehh-tools/src/web/backend.rs",
        "crates/mehh-tools/src/web/mehhsearch_fetch.rs",
        "crates/mehh-tools/src/web/research_tool.rs",
    ] {
        assert!(
            root.join(required).is_file(),
            "required Mehhsearch adapter file missing: {required}"
        );
    }
    let search_src = fs::read_to_string(root.join("crates/mehh-tools/src/web/search_tool.rs"))
        .expect("web/search_tool.rs readable");
    assert!(
        search_src.contains("search_backend"),
        "web/search_tool.rs must delegate to search_backend"
    );
}

#[test]
fn stop_wiring_guard_python_self_test_passes() {
    let root = workspace_root();
    let script = root.join(".agents/hooks/stop_wiring_guard.py");
    assert!(script.is_file(), "missing {}", script.display());

    let mut failures = Vec::new();
    for py in ["python", "python3"] {
        match std::process::Command::new(py)
            .arg("-B")
            .arg(&script)
            .arg("--self-test")
            .output()
        {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                assert!(
                    stdout.contains("stop_wiring_guard self-test passed"),
                    "unexpected output from `{py}`: {stdout}"
                );
                return;
            }
            Ok(out) => {
                failures.push(format!(
                    "{py}: exit {:?}, stderr: {}",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Err(e) => failures.push(format!("{py}: spawn error: {e}")),
        }
    }
    panic!(
        "stop_wiring_guard.py --self-test failed under all python interpreters:\n{}",
        failures.join("\n")
    );
}

#[test]
fn schema_enums_have_production_producers_and_no_dead_variants() {
    let root = workspace_root();

    let session_types_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/session/types.rs"))
            .expect("session/types.rs readable");
    let session_types_code = extract_production_views(&session_types_src).code_only;
    let entry_variants = extract_pub_enum_variants(&session_types_code, "SessionEntryKind");
    assert!(
        entry_variants.len() >= 10,
        "expected >= 10 SessionEntryKind variants, got {entry_variants:?}"
    );

    let state_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/interactive/state.rs"))
            .expect("interactive/state.rs readable");
    let state_code = extract_production_views(&state_src).code_only;
    let outcome_variants = extract_pub_enum_variants(&state_code, "SlashCommandOutcome");
    assert!(
        outcome_variants.len() >= 8,
        "expected >= 8 SlashCommandOutcome variants, got {outcome_variants:?}"
    );

    let mut prod_corpus = String::new();
    for (rel, abs) in collect_crate_rs_files(&root) {
        if is_pure_test_module(&rel) {
            continue;
        }
        let src = fs::read_to_string(&abs).expect("readable source");
        prod_corpus.push_str(&extract_production_views(&src).code_only);
        prod_corpus.push('\n');
    }

    const LEGACY_READ_ONLY_VARIANTS: &[&str] = &[];
    const PUBLIC_API_EXTENSION_VARIANTS: &[&str] = &["Usage", "Custom", "CustomMessage", "Label"];

    let has_constructor = |enum_name: &str, variant: &str| -> bool {
        let qualified = format!("{enum_name}::{variant}");
        let mut search_from = 0usize;
        while let Some(rel_idx) = prod_corpus[search_from..].find(&qualified) {
            let abs_idx = search_from + rel_idx;
            let after_idx = abs_idx + qualified.len();
            let next_byte = prod_corpus.as_bytes().get(after_idx).copied();
            if next_byte.is_some_and(is_ident_byte) {
                search_from = after_idx;
                continue;
            }
            let prefix = prod_corpus[..abs_idx].trim_end();
            let prev_is_match_or_param = prefix.ends_with("matches!(")
                || prefix.ends_with("if let")
                || prefix.ends_with("while let");
            // Check after the variant (skipping optional `{ ... }` or `( ... )`) for `=>` (match arm) vs constructor.
            let rest_trimmed = prod_corpus[after_idx..].trim_start();
            let after_delims = if rest_trimmed.starts_with('{') {
                if let Some((_, close)) = extract_brace_span(rest_trimmed, 0) {
                    rest_trimmed[close + 1..].trim_start()
                } else {
                    rest_trimmed
                }
            } else if rest_trimmed.starts_with('(') {
                let bytes = rest_trimmed.as_bytes();
                let mut depth = 0usize;
                let mut end = 0usize;
                for (i, &b) in bytes.iter().enumerate() {
                    if b == b'(' {
                        depth += 1;
                    } else if b == b')' {
                        depth -= 1;
                        if depth == 0 {
                            end = i + 1;
                            break;
                        }
                    }
                }
                rest_trimmed[end..].trim_start()
            } else {
                rest_trimmed
            };
            let is_match_arm = after_delims.starts_with("=>") || after_delims.starts_with("if ") || after_delims.starts_with('|');
            let is_enum_decl = prefix.ends_with("enum");
            if !prev_is_match_or_param && !is_match_arm && !is_enum_decl {
                return true;
            }
            search_from = after_idx;
        }
        false
    };

    let mut missing = Vec::new();
    for v in &entry_variants {
        if LEGACY_READ_ONLY_VARIANTS.contains(&v.as_str())
            || PUBLIC_API_EXTENSION_VARIANTS.contains(&v.as_str())
        {
            continue;
        }
        if !has_constructor("SessionEntryKind", v) {
            missing.push(format!("SessionEntryKind::{v} has no production constructor"));
        }
    }

    let events_mod_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/interactive/events/mod.rs"))
            .expect("interactive/events/mod.rs readable");
    let events_mod_code = extract_production_views(&events_mod_src).code_only;

    for v in &outcome_variants {
        if !has_constructor("SlashCommandOutcome", v) {
            missing.push(format!("SlashCommandOutcome::{v} has no production constructor"));
        }
    }
    for v in &outcome_variants {
        let arm_pat = format!("SlashCommandOutcome::{v}");
        if events_mod_code.contains(&arm_pat) && !has_constructor("SlashCommandOutcome", v) {
            missing.push(format!(
                "interactive/events/mod.rs handles {arm_pat} which has no production producer"
            ));
        }
    }

    assert!(
        missing.is_empty(),
        "Schema enum production producer audit failed:\n{}",
        missing.join("\n")
    );
}

#[test]
fn dual_core_security_and_wiring_invariants() {
    let root = workspace_root();

    // 1. ReadLimits::acquire_owned must acquire host -> web_total -> global (no cross-host HOL blocking).
    let sched_src = fs::read_to_string(root.join("crates/mehh-agent/src/scheduling.rs"))
        .expect("scheduling.rs readable");
    let sched_code = extract_production_views(&sched_src).code_only;
    let acq_body = extract_fn_body(&sched_code, "pub async fn acquire_owned(")
        .expect("ReadLimits::acquire_owned must exist");
    let web_arm_start = acq_body
        .find("ConcurrencyBucket::Web(")
        .expect("Web arm in acquire_owned");
    let web_arm = &acq_body[web_arm_start..];
    let host_pos = web_arm
        .find("acquire_or_cancel(host_sem")
        .expect("host_sem acquire in Web arm");
    let web_total_pos = web_arm
        .find("acquire_or_cancel(Arc::clone(&self.web_total)")
        .expect("web_total acquire in Web arm");
    let global_pos = web_arm
        .find("acquire_or_cancel(Arc::clone(&self.global)")
        .expect("global acquire in Web arm");
    assert!(
        host_pos < web_total_pos && web_total_pos < global_pos,
        "ReadLimits::acquire_owned must acquire host -> web_total -> global"
    );

    // 2. bench_summary::write_summary must use create_restricted_file on Windows and o_nofollow_flag on Unix.
    let summary_src = fs::read_to_string(root.join("crates/mehh-cli/src/bench_summary.rs"))
        .expect("bench_summary.rs readable");
    let summary_code = extract_production_views(&summary_src).code_only;
    let write_body = extract_fn_body(&summary_code, "fn write_summary(")
        .expect("bench_summary::write_summary must exist");
    assert!(
        write_body.contains("mehh_tools::create_restricted_file("),
        "write_summary must use create_restricted_file on Windows to prevent reparse TOCTOU / default DACL"
    );
    assert!(
        write_body.contains("mehh_tools::o_nofollow_flag("),
        "write_summary must use o_nofollow_flag on Unix"
    );

    // 3. verification_state.rs: git --no-optional-locks, R/C checks both status bytes keeping destination path,
    //    component check rejects Drive/Root/ParentDir, and dirtying clears stale l1_passed.
    let vs_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/verification_state.rs"))
            .expect("verification_state.rs readable");
    let vs_views = extract_production_views(&vs_src);
    assert!(
        vs_views.comment_free.contains("--no-optional-locks")
            && vs_views.comment_free.contains("core.fsmonitor=false"),
        "verification_state must pass --no-optional-locks and -c core.fsmonitor=false to git"
    );
    assert!(
        vs_views.code_only.contains("status[0]") && vs_views.code_only.contains("status[1]"),
        "porcelain-z rename/copy parsing must inspect both status[0] and status[1]"
    );
    assert!(
        vs_views.code_only.contains("self.l1_passed = None"),
        "verification_state must clear stale l1_passed when new edits occur"
    );
    assert!(
        vs_views.code_only.contains("Component::Normal")
            && vs_views.code_only.contains("Component::CurDir"),
        "file_stat_within_cwd must restrict components to Normal | CurDir"
    );
    let obs_body = extract_fn_body(&vs_views.code_only, "pub(crate) async fn observe_after_tool_call(")
        .expect("observe_after_tool_call must exist in verification_state.rs");
    let vs_snap_idx = obs_body
        .find("snapshot_dirty_code_files(")
        .expect("snapshot_dirty_code_files call in observe_after_tool_call");
    let vs_snap_args = &obs_body[vs_snap_idx..];
    let vs_snap_end = vs_snap_args
        .find(')')
        .expect("closing paren for snapshot_dirty_code_files");
    assert!(
        vs_snap_args[..vs_snap_end].contains("trusted")
            && !vs_snap_args[..vs_snap_end]
                .split(',')
                .nth(1)
                .is_some_and(|a| a.trim() == "true"),
        "observe_after_tool_call must forward trusted, not literal true"
    );
    assert!(
        obs_body.contains("!cancel.is_cancelled()")
            && obs_body.contains("st.dirty = true")
            && obs_body.contains("st.git_baseline = None"),
        "observe_after_tool_call must fail closed when snapshot fails without cancellation"
    );

    // 4. agent_session/prompt.rs and subagent/runner.rs must call shared observe_after_tool_call
    //    with after_trusted, gate git snapshot behind enabled(), and bail on cancellation.
    let prompt_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/agent_session/prompt.rs"))
            .expect("prompt.rs readable");
    let prompt_code = extract_production_views(&prompt_src).code_only;
    let snap_call_body = extract_fn_body(&prompt_code, "fn prepare_prompt_content_with_expand(")
        .expect("prepare_prompt_content_with_expand must exist in prompt.rs");
    assert!(
        !snap_call_body.contains("lw.reset_for_new_prompt("),
        "prepare_prompt_content_with_expand must not reset lead_worker on overflow/retry turns"
    );
    let obs_call_idx = snap_call_body
        .find("observe_after_tool_call(")
        .expect("observe_after_tool_call call in prepare_prompt_content_with_expand");
    let obs_call_args = &snap_call_body[obs_call_idx..];
    let obs_call_end = obs_call_args
        .find(')')
        .expect("closing paren for observe_after_tool_call");
    assert!(
        obs_call_args[..obs_call_end].contains("after_trusted")
            && !obs_call_args[..obs_call_end]
                .split(',')
                .nth(3)
                .is_some_and(|a| a.trim() == "true"),
        "observe_after_tool_call in prompt.rs must receive after_trusted, not literal true"
    );
    let begin_ext_body = extract_fn_body(&prompt_code, "fn begin_new_external_user_prompt(")
        .expect("begin_new_external_user_prompt must exist in prompt.rs");
    assert!(
        begin_ext_body.contains("verification_state::enabled(")
            && begin_ext_body.contains("cancel.is_cancelled()"),
        "begin_new_external_user_prompt must gate git snapshot behind enabled() and respect cancellation"
    );
    let prompt_ext_body = extract_fn_body(&prompt_code, "fn on_new_external_user_prompt(")
        .expect("on_new_external_user_prompt must exist in prompt.rs");
    assert!(
        prompt_ext_body.contains("self.begin_new_external_user_prompt(cancel)")
            && prompt_ext_body.contains("pending.finish(cancel).await"),
        "on_new_external_user_prompt must delegate to begin_new_external_user_prompt and finish"
    );
    let prompt_expand_body = extract_fn_body(&prompt_code, "pub async fn prompt_content_with_expand(")
        .expect("prompt_content_with_expand must exist in prompt.rs");
    let ext_idx = prompt_expand_body
        .find("self.on_new_external_user_prompt(&pre_cancel).await;")
        .expect("on_new_external_user_prompt call in prompt_content_with_expand");
    let after_ext_stmt = prompt_expand_body[ext_idx..].split('\n').skip(1).take(3).collect::<Vec<_>>().join(" ");
    assert!(
        after_ext_stmt.contains("pre_cancel.is_cancelled()"),
        "prompt_content_with_expand must bail if pre_cancel fired during on_new_external_user_prompt"
    );
    let runner_check_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/subagent/runner.rs"))
            .expect("subagent/runner.rs readable");
    let runner_check_code = extract_production_views(&runner_check_src).code_only;
    let runner_obs_idx = runner_check_code
        .find("observe_after_tool_call(")
        .expect("observe_after_tool_call call in subagent/runner.rs");
    let runner_obs_args = &runner_check_code[runner_obs_idx..];
    let runner_obs_end = runner_obs_args
        .find(')')
        .expect("closing paren for observe_after_tool_call in runner.rs");
    assert!(
        runner_obs_args[..runner_obs_end].contains("after_trusted")
            && !runner_obs_args[..runner_obs_end]
                .split(',')
                .nth(3)
                .is_some_and(|a| a.trim() == "true"),
        "observe_after_tool_call in subagent/runner.rs must receive after_trusted, not literal true"
    );
    let tasks_src = fs::read_to_string(
        root.join("crates/mehh-coding-agent/src/interactive/events/tasks.rs"),
    )
    .expect("interactive/events/tasks.rs readable");
    let tasks_code = extract_production_views(&tasks_src).code_only;
    assert!(
        tasks_code.contains("begin_new_external_user_prompt(")
            && !tasks_code.contains("snapshot_for_new_prompt("),
        "TUI tasks.rs must reuse begin_new_external_user_prompt instead of duplicating snapshot logic"
    );

    // 5. classify_verification must delegate to is_verification_probe_word, which must exclude
    //    go test -c / -list / -compile / -toolexec / cargo --config / = forms.
    let ep_src = fs::read_to_string(root.join("crates/mehh-execpolicy/src/lib.rs"))
        .expect("mehh-execpolicy/src/lib.rs readable");
    let ep_views = extract_production_views(&ep_src);
    let cv_span = extract_fn_span(&ep_views.code_only, "fn classify_verification(")
        .expect("classify_verification must exist");
    let cv_cf = &ep_views.comment_free[cv_span.0..cv_span.1];
    let rej_start = cv_cf
        .find("args.iter().any(")
        .expect("classify_verification flag rejection block");
    let rej_block = &cv_cf[rej_start..];
    assert!(
        rej_block.contains("is_verification_probe_word("),
        "classify_verification rejection block must delegate to is_verification_probe_word"
    );
    let probe_span = extract_fn_span(&ep_views.code_only, "fn is_verification_probe_word(")
        .expect("is_verification_probe_word must exist");
    let probe_cf = &ep_views.comment_free[probe_span.0..probe_span.1];
    for flag in [
        "\"-c\"",
        "\"-list\"",
        "\"-compile\"",
        "\"-list=\"",
        "\"--list=\"",
        "\"--collect-only=\"",
        "\"--config\"",
        "\"-toolexec\"",
    ] {
        assert!(
            probe_cf.contains(flag),
            "is_verification_probe_word must explicitly exclude {flag}"
        );
    }

    // 6. Task 16 semantic anti-loop must be gated behind MEHH_BENCH_VARIANT ("loop" | "bundle")
    //    via one shared helper called by both parent and child (no inline duplication).
    let ti_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/tool_inspection.rs"))
        .expect("tool_inspection.rs readable");
    let ti_views = extract_production_views(&ti_src);
    let sn_span = extract_fn_span(&ti_views.code_only, "pub fn semantic_nudge_enabled(")
        .expect("semantic_nudge_enabled helper must exist in tool_inspection.rs");
    let sn_cf = &ti_views.comment_free[sn_span.0..sn_span.1];
    assert!(
        sn_cf.contains("option_env!(\"MEHH_BENCH_VARIANT\")")
            && sn_cf.contains("\"loop\"")
            && sn_cf.contains("\"bundle\""),
        "semantic_nudge_enabled must gate intervention behind MEHH_BENCH_VARIANT (loop | bundle)"
    );
    let apply_body = extract_fn_body(&ti_views.code_only, "pub fn apply_semantic_anti_loop(")
        .expect("apply_semantic_anti_loop helper must exist in tool_inspection.rs");
    assert!(
        apply_body.contains("semantic_nudge_enabled("),
        "apply_semantic_anti_loop must enforce semantic_nudge_enabled"
    );
    let runner_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/subagent/runner.rs"))
        .expect("subagent/runner.rs readable");
    let runner_code = extract_production_views(&runner_src).code_only;
    for (label, code) in [
        ("agent_session/prompt.rs", &prompt_code),
        ("subagent/runner.rs", &runner_code),
    ] {
        assert!(
            code.contains("apply_semantic_anti_loop("),
            "{label} must call the shared apply_semantic_anti_loop helper"
        );
        assert!(
            !code.contains("AntiLoopPolicy::SemanticNudge"),
            "{label} must not duplicate inline SemanticNudge intervention logic"
        );
        assert!(
            code.contains("semantic_nudge_enabled("),
            "{label} must gate record_semantic_break_outcome behind semantic_nudge_enabled"
        );
    }
}

#[test]
fn verify_timeouts_wired_end_to_end() {
    let root = workspace_root();
    let settings_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/settings.rs"))
        .expect("settings.rs readable");
    let settings_code = extract_production_views(&settings_src).code_only;
    assert!(
        settings_code.contains("merge_verify_timeouts(")
            && settings_code.contains("enforce_verify_timeouts_guard("),
        "settings.rs must both merge and guard verify_timeouts per field"
    );

    let mod_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/agent_session/mod.rs"))
        .expect("agent_session/mod.rs readable");
    let mod_code = extract_production_views(&mod_src).code_only;
    assert!(
        mod_code.contains("verify_timeouts: self.settings.verify_timeouts"),
        "agent_session/mod.rs must forward self.settings.verify_timeouts into AutoVerifyRuntime"
    );

    let prompt_src =
        fs::read_to_string(root.join("crates/mehh-coding-agent/src/agent_session/prompt.rs"))
            .expect("agent_session/prompt.rs readable");
    let prompt_code = extract_production_views(&prompt_src).code_only;
    assert!(
        prompt_code.contains("self.settings.verify_timeouts"),
        "agent_session/prompt.rs must forward self.settings.verify_timeouts into AutoVerifyRuntime"
    );

    let pec_src = fs::read_to_string(root.join("crates/mehh-coding-agent/src/post_edit_check.rs"))
        .expect("post_edit_check.rs readable");
    let pec_code = extract_production_views(&pec_src).code_only;
    for getter in ["rust_ms()", "python_ms()", "ts_ms()", "go_ms()"] {
        assert!(
            pec_code.contains(&format!("rt.verify_timeouts.{getter}")),
            "post_edit_check.rs must consume rt.verify_timeouts.{getter}"
        );
    }
}
