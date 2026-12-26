#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const STALE_AGENTS_TOKENS: &[&str] = &[
    "packages/tui",
    "packages/coding-agent",
    "packages/ai",
    "models.generated.ts",
    "biome.json",
    "tsconfig.base.json",
    "vitest",
    "FEATURE_MAP.md",
    "docs/superpowers/",
    "landing/README.md",
];

const AGENTS_MD_MAX_BYTES: usize = 1600;
const AGENTS_MD_MAX_NONEMPTY_LINES: usize = 15;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/mehh-cli must live two levels below workspace root")
        .to_path_buf()
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn extract_quoted_value(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    let quote = trimmed.as_bytes().first().copied()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let rest = &trimmed[1..];
    let end = rest.find(quote as char)?;
    Some(&rest[..end])
}

fn extract_inline_package_name(rhs: &str) -> Option<&str> {
    let bytes = rhs.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = rhs[search_from..].find("package") {
        let start = search_from + rel;
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let after_kw = start + "package".len();
        let right_ok = after_kw < bytes.len() && !is_ident_byte(bytes[after_kw]);
        if left_ok && right_ok {
            let after_ws = rhs[after_kw..].trim_start();
            if let Some(after_eq) = after_ws.strip_prefix('=') {
                if let Some(pkg) = extract_quoted_value(after_eq) {
                    return Some(pkg);
                }
            }
        }
        search_from = start + 1;
    }
    None
}

fn parse_internal_deps(cargo_toml: &str) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    let mut in_prod_deps = false;
    let mut in_named_dep_section = false;

    for raw_line in cargo_toml.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            in_prod_deps = line == "[dependencies]"
                || line == "[build-dependencies]"
                || (line.starts_with("[target.")
                    && (line.ends_with(".dependencies]") || line.ends_with(".build-dependencies]")));
            in_named_dep_section = false;

            let named_section = line
                .strip_prefix("[dependencies.")
                .or_else(|| line.strip_prefix("[build-dependencies."))
                .or_else(|| {
                    if line.starts_with("[target.") {
                        line.split_once(".dependencies.")
                            .or_else(|| line.split_once(".build-dependencies."))
                            .map(|(_, rest)| rest)
                    } else {
                        None
                    }
                });
            if let Some(rest) = named_section {
                if let Some(name) = rest.strip_suffix(']') {
                    in_named_dep_section = true;
                    let name = name.trim().trim_matches('"').trim_matches('\'');
                    if name.starts_with("mehh-") {
                        deps.insert(name.to_string());
                    }
                }
            }
            continue;
        }

        if in_named_dep_section {
            if let Some((lhs, rhs)) = line.split_once('=') {
                if lhs.trim() == "package" {
                    if let Some(pkg) = extract_quoted_value(rhs) {
                        if pkg.starts_with("mehh-") {
                            deps.insert(pkg.to_string());
                        }
                    }
                }
            }
            continue;
        }

        if !in_prod_deps {
            continue;
        }

        if let Some((lhs, rhs)) = line.split_once('=') {
            let key = lhs.split('.').next().unwrap_or("").trim();
            let key = key.trim_matches('"').trim_matches('\'');
            if key.starts_with("mehh-") {
                deps.insert(key.to_string());
            } else if let Some(pkg) = extract_inline_package_name(rhs) {
                if pkg.starts_with("mehh-") {
                    deps.insert(pkg.to_string());
                }
            }
        }
    }

    deps
}

fn parse_workspace_members(root_cargo_toml: &str) -> BTreeSet<String> {
    let mut members = BTreeSet::new();
    let mut in_workspace = false;
    let mut in_members_array = false;

    for raw_line in root_cargo_toml.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_workspace = line == "[workspace]";
            in_members_array = false;
            continue;
        }
        if !in_workspace {
            continue;
        }
        let scan = if in_members_array {
            line
        } else if let Some((lhs, rhs)) = line.split_once('=') {
            if lhs.trim() == "members" {
                in_members_array = true;
                rhs.trim()
            } else {
                continue;
            }
        } else {
            continue;
        };

        let mut rest = scan;
        while let Some(q1) = rest.find('"') {
            rest = &rest[q1 + 1..];
            let Some(q2) = rest.find('"') else {
                break;
            };
            let entry = &rest[..q2];
            let crate_name = entry.strip_prefix("crates/").unwrap_or(entry);
            members.insert(crate_name.to_string());
            rest = &rest[q2 + 1..];
        }
        if scan.contains(']') {
            in_members_array = false;
        }
    }

    members
}

fn has_lints_configured(cargo_toml: &str) -> bool {
    let mut section = String::new();

    for raw_line in cargo_toml.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line.to_string();
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once('=') {
            if section == "[lints]" && lhs.trim() == "workspace" && rhs.trim() == "true" {
                return true;
            }
        }
    }

    false
}

fn has_utf8_bom(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xEF, 0xBB, 0xBF])
}

fn find_stale_agents_tokens(content: &str) -> Vec<&'static str> {
    STALE_AGENTS_TOKENS
        .iter()
        .copied()
        .filter(|token| content.contains(token))
        .collect()
}

fn extract_repo_paths_from_markdown(md: &str) -> Vec<String> {
    let mut paths = BTreeSet::new();
    let mut rest = md;
    while let Some(start) = rest.find('`') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('`') else {
            break;
        };
        let token = rest[..end].trim();
        rest = &rest[end + 1..];

        if token.contains('*') || token.contains(' ') || token.is_empty() {
            continue;
        }
        let cleaned = token
            .split('#')
            .next()
            .unwrap_or(token)
            .split(':')
            .next()
            .unwrap_or(token);
        let is_repo_path = cleaned.starts_with("crates/")
            || cleaned.starts_with(".github/")
            || cleaned.starts_with(".agents/")
            || matches!(
                cleaned,
                "Cargo.toml" | "clippy.toml" | "deny.toml" | "AGENTS.md"
            );
        if is_repo_path {
            paths.insert(cleaned.to_string());
        }
    }
    paths.into_iter().collect()
}

fn allowed_crate_layers() -> BTreeMap<&'static str, BTreeSet<&'static str>> {
    let mut map = BTreeMap::new();
    // Layer 0: foundations (no internal mehh-* dependencies)
    map.insert("mehh-ai", BTreeSet::new());
    map.insert("mehh-execpolicy", BTreeSet::new());
    map.insert("mehh-sandbox", BTreeSet::new());
    map.insert("mehh-tui", BTreeSet::new());
    // Vendored Mehhsearch fork: depends on no internal mehh-* crate.
    map.insert("mehh-search", BTreeSet::new());
    // Layer 1: core agent loop
    map.insert("mehh-agent", BTreeSet::from(["mehh-ai"]));
    // Layer 2: capabilities (no cross-dependencies, no mehh-tui or mehh-coding-agent)
    map.insert(
        "mehh-mcp",
        BTreeSet::from(["mehh-agent", "mehh-ai", "mehh-sandbox"]),
    );
    map.insert(
        "mehh-tools",
        BTreeSet::from(["mehh-agent", "mehh-ai", "mehh-sandbox", "mehh-search"]),
    );
    // Layer 3: session/TUI orchestration
    map.insert(
        "mehh-coding-agent",
        BTreeSet::from([
            "mehh-agent",
            "mehh-ai",
            "mehh-execpolicy",
            "mehh-mcp",
            "mehh-sandbox",
            "mehh-tools",
            "mehh-tui",
        ]),
    );
    // Layer 4: CLI binary entrypoint
    map.insert(
        "mehh-cli",
        BTreeSet::from(["mehh-agent", "mehh-ai", "mehh-coding-agent", "mehh-tools"]),
    );
    map
}

fn collect_files_with_extensions(dir: &Path, exts: &[&str], out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).expect("directory must be readable");
    for entry in entries {
        let entry = entry.expect("dir entry must be readable");
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("target") {
                continue;
            }
            collect_files_with_extensions(&path, exts, out);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if exts.contains(&ext) {
                out.push(path);
            }
        }
    }
}

const ALLOWED_HTTP_CLIENT_CONSTRUCTOR_FILES: &[&str] = &["crates/mehh-ai/src/http_safety.rs"];
// Upstream Mehhsearch HTTP client constructors; `mehh-search` has its own
// public-only DNS resolver and destination-policy funnel, and does not depend
// on `mehh-ai`. Constructors are allowed only in the files below, capped at
// the per-file builder budget in
// `ALLOWED_MEHHSEARCH_HTTP_CLIENT_BUILDER_COUNTS`; `Client::new` /
// `Client::default` / `reqwest::get` stay banned even there, and any new
// HTTP client constructor elsewhere in `mehh-search` must still fail this
// guardrail.
const ALLOWED_MEHHSEARCH_HTTP_CLIENT_FILES: &[&str] = &[
    "crates/mehh-search/src/aggregator.rs",
    "crates/mehh-search/src/fetch/direct.rs",
    "crates/mehh-search/src/network.rs",
    "crates/mehh-search/src/research/planner.rs",
];
// Per-file cap on counted builders (`reqwest::Client::builder(` plus
// `reqwest::blocking::Client::builder(`) in production code. `direct.rs`
// legitimately carries the async PageReader builder and the blocking
// public-client builder.
const ALLOWED_MEHHSEARCH_HTTP_CLIENT_BUILDER_COUNTS: &[(&str, usize)] = &[
    ("crates/mehh-search/src/aggregator.rs", 1),
    ("crates/mehh-search/src/fetch/direct.rs", 2),
    ("crates/mehh-search/src/network.rs", 1),
    ("crates/mehh-search/src/research/planner.rs", 1),
];

const ALLOWED_RAW_KEYCODE_FILES: &[&str] = &[
    "crates/mehh-tui/src/keys.rs",
    "crates/mehh-tui/src/paste_burst.rs",
];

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

fn blank_comments_and_literals(src: &str) -> Vec<u8> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = bytes.to_vec();
    let mut i = 0usize;

    while i < n {
        // Line comment: // ...
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            blank_range_preserving_newlines(&mut out, start, i);
            continue;
        }

        // Nested block comment: /* ... */
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let start = i;
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < n && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            blank_range_preserving_newlines(&mut out, start, i);
            continue;
        }

        // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        let prev_is_ident = i > 0 && is_ident_byte(bytes[i - 1]);
        let raw_hash_start = if !prev_is_ident && bytes[i] == b'r' {
            Some(i + 1)
        } else if !prev_is_ident
            && (bytes[i] == b'b' || bytes[i] == b'c')
            && i + 1 < n
            && bytes[i + 1] == b'r'
        {
            Some(i + 2)
        } else {
            None
        };
        if let Some(hash_start) = raw_hash_start {
            let mut hashes = 0usize;
            while hash_start + hashes < n && bytes[hash_start + hashes] == b'#' {
                hashes += 1;
            }
            if hash_start + hashes < n && bytes[hash_start + hashes] == b'"' {
                let start = i;
                let mut j = hash_start + hashes + 1;
                while j < n {
                    if bytes[j] == b'"'
                        && j + 1 + hashes <= n
                        && bytes[j + 1..j + 1 + hashes].iter().all(|&b| b == b'#')
                    {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                blank_range_preserving_newlines(&mut out, start, j);
                i = j;
                continue;
            }
        }

        // Standard string literal: "...", b"...", c"..."
        let str_quote = if bytes[i] == b'"' {
            Some(i)
        } else if !prev_is_ident
            && (bytes[i] == b'b' || bytes[i] == b'c')
            && i + 1 < n
            && bytes[i + 1] == b'"'
        {
            Some(i + 1)
        } else {
            None
        };
        if let Some(q) = str_quote {
            let start = i;
            let mut j = q + 1;
            while j < n {
                if bytes[j] == b'\\' {
                    j = (j + 2).min(n);
                } else if bytes[j] == b'"' {
                    j += 1;
                    break;
                } else {
                    j += 1;
                }
            }
            blank_range_preserving_newlines(&mut out, start, j);
            i = j;
            continue;
        }

        // Character / byte literal ('x', '\'', '\u{...}', b'x') without consuming lifetimes ('a)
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
                    blank_range_preserving_newlines(&mut out, i, end_q + 1);
                    i = end_q + 1;
                    continue;
                }
            } else if q + 1 < n && bytes[q + 1] != b'\'' && bytes[q + 1] != b'\n' {
                if let Some(ch) = src[q + 1..].chars().next() {
                    let after_ch = q + 1 + ch.len_utf8();
                    if after_ch < n && bytes[after_ch] == b'\'' {
                        blank_range_preserving_newlines(&mut out, i, after_ch + 1);
                        i = after_ch + 1;
                        continue;
                    }
                }
            }
        }

        i += 1;
    }

    out
}

fn parse_attr_end_with_kind(buf: &[u8], start: usize) -> Option<(usize, bool, String)> {
    let n = buf.len();
    if start >= n || buf[start] != b'#' {
        return None;
    }
    let mut i = start + 1;
    while i < n && buf[i].is_ascii_whitespace() {
        i += 1;
    }
    let is_inner = i < n && buf[i] == b'!';
    if is_inner {
        i += 1;
        while i < n && buf[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    if i >= n || buf[i] != b'[' {
        return None;
    }
    let inner_start = i + 1;
    let mut depth = 1usize;
    i += 1;
    while i < n && depth > 0 {
        match buf[i] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    if depth != 0 {
        return None;
    }
    let inner_end = i - 1;
    let compact: String = buf[inner_start..inner_end]
        .iter()
        .filter(|b| !b.is_ascii_whitespace())
        .map(|&b| b as char)
        .collect();
    Some((i, is_inner, compact))
}

fn parse_outer_attr_end(buf: &[u8], start: usize) -> Option<(usize, String)> {
    let (end, is_inner, compact) = parse_attr_end_with_kind(buf, start)?;
    (!is_inner).then_some((end, compact))
}

fn peek_annotated_item_keyword(buf: &[u8], cursor: usize) -> &str {
    let n = buf.len();
    let mut peek = skip_ws(buf, cursor);
    loop {
        peek = skip_ws(buf, peek);
        if peek >= n || !is_ident_byte(buf[peek]) {
            return "";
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
                    return "";
                }
                peek = after;
            }
            "extern" => {
                let after = skip_ws(buf, next);
                let (next_word, _) = read_word(buf, after);
                if matches!(next_word, "fn" | "crate") || (after < n && buf[after] == b'{') {
                    peek = after;
                } else {
                    return "extern";
                }
            }
            "const" => {
                let after = skip_ws(buf, next);
                let (next_word, _) = read_word(buf, after);
                if matches!(next_word, "fn" | "unsafe" | "extern") {
                    peek = after;
                } else {
                    return "const";
                }
            }
            other => return other,
        }
    }
}

fn has_nonempty_reason_in_raw_attr(raw_attr: &str) -> bool {
    let bytes = raw_attr.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while i < n {
        let left_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if left_ok && raw_attr[i..].starts_with("reason") {
            let after_kw = i + "reason".len();
            if after_kw < n && !is_ident_byte(bytes[after_kw]) {
                let mut pos = skip_ws(bytes, after_kw);
                if pos < n && bytes[pos] == b'=' {
                    pos = skip_ws(bytes, pos + 1);
                    if pos < n && bytes[pos] == b'"' {
                        let start = pos + 1;
                        let mut end = start;
                        while end < n {
                            if bytes[end] == b'\\' {
                                end = (end + 2).min(n);
                            } else if bytes[end] == b'"' {
                                let content = &raw_attr[start..end];
                                if !content.trim().is_empty() {
                                    return true;
                                }
                                break;
                            } else {
                                end += 1;
                            }
                        }
                    } else if pos < n && bytes[pos] == b'r' {
                        let mut hashes = 0usize;
                        let mut p = pos + 1;
                        while p < n && bytes[p] == b'#' {
                            hashes += 1;
                            p += 1;
                        }
                        if p < n && bytes[p] == b'"' {
                            let start = p + 1;
                            let closing: String = std::iter::once('"')
                                .chain(std::iter::repeat_n('#', hashes))
                                .collect();
                            if let Some(rel_end) = raw_attr[start..].find(&closing) {
                                let content = &raw_attr[start..start + rel_end];
                                if !content.trim().is_empty() {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    false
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

    // Bucket 1: semicolon-terminated items (`use foo::{a, b};`, `const`, `static`, `type`, `extern crate`)
    if matches!(first_kw, "use" | "type" | "static" | "const" | "crate") {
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

    // Bucket 2: brace-or-semicolon items and control-flow blocks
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

    // Bucket 3: brace-delimited macros (`thread_local! { ... }`), struct fields, enum variants, and statements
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

fn strip_non_code_and_cfg_test(src: &str) -> String {
    let mut buf = blank_comments_and_literals(src);
    let n = buf.len();
    let mut i = 0usize;

    while i < n {
        if buf[i] == b'#' {
            if let Some((mut cursor, compact)) = parse_outer_attr_end(&buf, i) {
                if is_cfg_test_attr(&compact) {
                    // Consume any chained outer attributes on the same annotated target.
                    loop {
                        let ws = skip_ws(&buf, cursor);
                        if let Some((next_end, _)) = parse_outer_attr_end(&buf, ws) {
                            cursor = next_end;
                        } else {
                            cursor = ws;
                            break;
                        }
                    }
                    let node_end = find_annotated_node_end(&buf, cursor);
                    blank_range_preserving_newlines(&mut buf, i, node_end);
                    i = node_end;
                    continue;
                }
                i = cursor;
                continue;
            }
        }
        i += 1;
    }

    String::from_utf8(buf).expect("blanking ASCII tokens preserves valid UTF-8")
}

fn is_pure_test_module_path(norm_path: &str) -> bool {
    norm_path.ends_with("/tests.rs")
        || norm_path.ends_with("_tests.rs")
        || norm_path.contains("/tests/")
}

fn contains_token_bounded(haystack: &str, needle: &str, forbid_colon_prefix: bool) -> bool {
    let bytes = haystack.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = haystack[search_from..].find(needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        let left_ok = if start == 0 {
            true
        } else {
            let prev = bytes[start - 1];
            !is_ident_byte(prev) && (!forbid_colon_prefix || prev != b':')
        };
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        search_from = start + 1;
    }
    false
}

fn find_unhardened_http_client_violations(rel_path: &str, raw_src: &str) -> Vec<String> {
    let norm_path = rel_path.replace('\\', "/");
    if is_pure_test_module_path(&norm_path) {
        return Vec::new();
    }

    let prod_src = strip_non_code_and_cfg_test(raw_src);
    let compact: String = prod_src.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let mut violations = Vec::new();

    if ALLOWED_HTTP_CLIENT_CONSTRUCTOR_FILES.contains(&norm_path.as_str()) {
        if !compact.contains("redirect::Policy::none()")
            || !compact.contains("SafeDnsResolver")
            || !compact.contains(".no_proxy()")
        {
            violations.push(format!(
                "{norm_path}: centralized HTTP client builder must enforce `redirect::Policy::none()`, `SafeDnsResolver`, and `.no_proxy()`"
            ));
        }
        if compact.matches("reqwest::Client::builder(").count() > 1 {
            violations.push(format!(
                "{norm_path}: expected at most one `reqwest::Client::builder(` inside centralized HTTP safety module"
            ));
        }
        for (idx, line) in prod_src.lines().enumerate() {
            for forbidden in ["reqwest::Client::new", "reqwest::Client::default", "reqwest::get"] {
                if contains_token_bounded(line, forbidden, false) {
                    violations.push(format!(
                        "{norm_path}:{} disallowed unhardened `{forbidden}` in centralized HTTP module",
                        idx + 1
                    ));
                }
            }
            for forbidden_unqualified in [
                "Client::new",
                "Client::default",
                "ClientBuilder::new",
                "ClientBuilder::default",
            ] {
                if contains_token_bounded(line, forbidden_unqualified, true) {
                    violations.push(format!(
                        "{norm_path}:{} disallowed unhardened `{forbidden_unqualified}` in centralized HTTP module",
                        idx + 1
                    ));
                }
            }
        }
        return violations;
    }
    if let Some(&(_, max_builders)) = ALLOWED_MEHHSEARCH_HTTP_CLIENT_BUILDER_COUNTS
        .iter()
        .find(|(path, _)| *path == norm_path.as_str())
    {
        let builder_count = compact.matches("reqwest::Client::builder(").count()
            + compact.matches("reqwest::blocking::Client::builder(").count();
        if builder_count > max_builders {
            violations.push(format!(
                "{norm_path}: expected at most {max_builders} HTTP client builder(s) in allowlisted Mehhsearch file, found {builder_count}"
            ));
        }
        let mut banned_found = false;
        for (idx, line) in prod_src.lines().enumerate() {
            for forbidden in [
                "reqwest::Client::new",
                "reqwest::Client::default",
                "reqwest::ClientBuilder",
                "reqwest::get",
            ] {
                if contains_token_bounded(line, forbidden, false) {
                    banned_found = true;
                    violations.push(format!(
                        "{norm_path}:{} disallowed unhardened `{forbidden}` in allowlisted Mehhsearch file",
                        idx + 1
                    ));
                }
            }
            for forbidden_unqualified in [
                "Client::new",
                "Client::default",
                "Client::builder",
                "ClientBuilder::new",
                "ClientBuilder::default",
            ] {
                if contains_token_bounded(line, forbidden_unqualified, true) {
                    banned_found = true;
                    violations.push(format!(
                        "{norm_path}:{} disallowed unhardened `{forbidden_unqualified}` in allowlisted Mehhsearch file",
                        idx + 1
                    ));
                }
            }
        }
        // Catch multiline banned forms (e.g. `reqwest::Client\n    ::new()`).
        if !banned_found {
            for forbidden in [
                "reqwest::Client::new",
                "reqwest::Client::default",
                "reqwest::ClientBuilder",
                "reqwest::get",
            ] {
                if contains_token_bounded(&compact, forbidden, false) {
                    violations.push(format!(
                        "{norm_path}: disallowed multiline `{forbidden}` in allowlisted Mehhsearch file"
                    ));
                }
            }
        }
        return violations;
    }

    const QUALIFIED_HTTP: &[&str] = &[
        "reqwest::Client::new",
        "reqwest::Client::builder",
        "reqwest::Client::default",
        "reqwest::ClientBuilder",
        "reqwest::get",
    ];
    const UNQUALIFIED_HTTP: &[&str] = &[
        "Client::new",
        "Client::builder",
        "Client::default",
        "ClientBuilder::new",
        "ClientBuilder::default",
    ];

    for (idx, line) in prod_src.lines().enumerate() {
        for qualified in QUALIFIED_HTTP {
            if contains_token_bounded(line, qualified, false) {
                violations.push(format!(
                    "{norm_path}:{} disallowed `{qualified}` outside centralized HTTP safety constructors (use `mehh_ai::http_safety::build_safe_http_client` or `default_http_client`)",
                    idx + 1
                ));
            }
        }
        for unqualified in UNQUALIFIED_HTTP {
            if contains_token_bounded(line, unqualified, true) {
                violations.push(format!(
                    "{norm_path}:{} disallowed `{unqualified}` outside centralized HTTP safety constructors (use `mehh_ai::http_safety::build_safe_http_client` or `default_http_client`)",
                    idx + 1
                ));
            }
        }
    }

    // Catch multiline calls (e.g., `reqwest::Client\n    ::builder()`).
    if violations.is_empty() {
        for qualified in QUALIFIED_HTTP {
            if contains_token_bounded(&compact, qualified, false) {
                violations.push(format!(
                    "{norm_path}: disallowed multiline `{qualified}` outside centralized HTTP safety constructors (use `mehh_ai::http_safety::build_safe_http_client` or `default_http_client`)"
                ));
            }
        }
        for unqualified in UNQUALIFIED_HTTP {
            if contains_token_bounded(&compact, unqualified, true) {
                violations.push(format!(
                    "{norm_path}: disallowed multiline `{unqualified}` outside centralized HTTP safety constructors (use `mehh_ai::http_safety::build_safe_http_client` or `default_http_client`)"
                ));
            }
        }
    }

    violations
}

fn find_raw_keycode_violations(rel_path: &str, raw_src: &str) -> Vec<String> {
    let norm_path = rel_path.replace('\\', "/");
    if is_pure_test_module_path(&norm_path)
        || ALLOWED_RAW_KEYCODE_FILES.contains(&norm_path.as_str())
    {
        return Vec::new();
    }

    let prod_src = strip_non_code_and_cfg_test(raw_src);
    let mut violations = Vec::new();

    for (idx, line) in prod_src.lines().enumerate() {
        for raw_token in ["KeyCode", "KeyModifiers"] {
            if contains_token_bounded(line, raw_token, false) {
                violations.push(format!(
                    "{norm_path}:{} raw `{raw_token}` outside TUI key normalization boundary (`crates/mehh-tui/src/keys.rs`)",
                    idx + 1
                ));
            }
        }
    }

    violations
}

fn has_multiline_cargo_run_block(workflow_yml: &str) -> bool {
    let lines: Vec<&str> = workflow_yml.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        let is_run_block = trimmed.starts_with("run: |")
            || trimmed.starts_with("run: >")
            || trimmed.starts_with("- run: |")
            || trimmed.starts_with("- run: >");
        if !is_run_block {
            continue;
        }
        let base_indent = line.len() - line.trim_start().len();
        for body_line in &lines[idx + 1..] {
            if body_line.trim().is_empty() {
                continue;
            }
            let indent = body_line.len() - body_line.trim_start().len();
            if indent <= base_indent {
                break;
            }
            let bytes = body_line.as_bytes();
            let mut from = 0usize;
            while let Some(rel) = body_line[from..].find("cargo") {
                let start = from + rel;
                let end = start + "cargo".len();
                let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
                let right_ok = end < bytes.len() && matches!(bytes[end], b' ' | b'\t');
                if left_ok && right_ok {
                    return true;
                }
                from = start + 1;
            }
        }
    }
    false
}

const ALLOWED_UNSAFE_FFI_PREFIX: &str = "crates/mehh-sandbox/";
const ALLOWED_UNSAFE_FFI_FILES: &[&str] = &["crates/mehh-coding-agent/src/settings.rs"];

fn find_unsafe_violations(rel_path: &str, raw_src: &str) -> Vec<String> {
    let norm_path = rel_path.replace('\\', "/");
    if is_pure_test_module_path(&norm_path) {
        return Vec::new();
    }
    let prod_src = strip_non_code_and_cfg_test(raw_src);
    let raw_lines: Vec<&str> = raw_src.lines().collect();
    let mut violations = Vec::new();
    let is_sandbox = norm_path.starts_with(ALLOWED_UNSAFE_FFI_PREFIX);
    let is_allowed_ffi = is_sandbox || ALLOWED_UNSAFE_FFI_FILES.contains(&norm_path.as_str());

    for (idx, line) in prod_src.lines().enumerate() {
        if !contains_token_bounded(line, "unsafe", false) {
            continue;
        }
        if !is_allowed_ffi {
            violations.push(format!(
                "{norm_path}:{} disallowed production `unsafe` outside OS FFI allowlist",
                idx + 1
            ));
            continue;
        }
        let start = idx.saturating_sub(3);
        let has_safety = raw_lines[start..=idx.min(raw_lines.len().saturating_sub(1))]
            .iter()
            .any(|l| {
                let trimmed = l.trim_start();
                trimmed.starts_with("//") && trimmed.contains("SAFETY:")
            });
        if !has_safety {
            violations.push(format!(
                "{norm_path}:{} production `unsafe` in allowed FFI code must have a `// SAFETY:` comment",
                idx + 1
            ));
        }
    }
    violations
}

const ALLOWED_STDOUT_PRINT_FILES: &[&str] = &[
    "crates/mehh-sandbox/src/bridge.rs",
    "crates/mehh-coding-agent/src/modes.rs",
    "crates/mehh-coding-agent/src/trust.rs",
    "crates/mehh-search/src/results/quality.rs",
];

fn find_stdout_print_violations(rel_path: &str, raw_src: &str) -> Vec<String> {
    let norm_path = rel_path.replace('\\', "/");
    if is_pure_test_module_path(&norm_path)
        || norm_path.starts_with("crates/mehh-cli/")
        || ALLOWED_STDOUT_PRINT_FILES.contains(&norm_path.as_str())
    {
        return Vec::new();
    }
    let prod_src = strip_non_code_and_cfg_test(raw_src);
    let mut violations = Vec::new();
    for (idx, line) in prod_src.lines().enumerate() {
        let bytes = line.as_bytes();
        for stem in ["println", "eprintln", "print", "eprint"] {
            let mut from = 0usize;
            while let Some(rel) = line[from..].find(stem) {
                let start = from + rel;
                let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
                if left_ok {
                    let mut after = start + stem.len();
                    while after < bytes.len() && matches!(bytes[after], b' ' | b'\t') {
                        after += 1;
                    }
                    if after < bytes.len() && bytes[after] == b'!' {
                        violations.push(format!(
                            "{norm_path}:{} disallowed `{stem}!` in TUI-reachable/core production code",
                            idx + 1
                        ));
                        break;
                    }
                }
                from = start + stem.len();
            }
        }
    }
    violations
}

const ALLOWED_MANUAL_BOM_STRIP_FILES: &[&str] = &[
    "crates/mehh-ai/src/unicode.rs",
    "crates/mehh-tui/src/theme.rs",
    "crates/mehh-search/src/robots.rs",
];

fn find_duplicate_bom_strip_violations(rel_path: &str, raw_src: &str) -> Vec<String> {
    let norm_path = rel_path.replace('\\', "/");
    if is_pure_test_module_path(&norm_path)
        || ALLOWED_MANUAL_BOM_STRIP_FILES.contains(&norm_path.as_str())
    {
        return Vec::new();
    }
    let prod_src = strip_non_code_and_cfg_test(raw_src);
    let mut violations = Vec::new();
    for (idx, (raw_line, prod_line)) in raw_src.lines().zip(prod_src.lines()).enumerate() {
        if prod_line.trim().is_empty() {
            continue;
        }
        let has_bom_literal = raw_line.contains("\\u{feff}") || raw_line.contains("\\u{FEFF}");
        let has_strip_call = raw_line.contains("strip_prefix") || raw_line.contains("trim_start_matches");
        if has_bom_literal && has_strip_call {
            violations.push(format!(
                "{norm_path}:{} manual UTF-8 BOM stripping outside allowlist (reuse `mehh_ai::strip_utf8_bom` or `mehh_ai::split_utf8_bom`)",
                idx + 1
            ));
        }
    }
    violations
}

fn find_lint_silencing_violations(rel_path: &str, raw_src: &str) -> Vec<String> {
    let norm_path = rel_path.replace('\\', "/");
    if is_pure_test_module_path(&norm_path) {
        return Vec::new();
    }
    let prod_src = strip_non_code_and_cfg_test(raw_src);
    let prod_bytes = prod_src.as_bytes();
    const FORBIDDEN_LINTS: &[&str] = &[
        "warnings",
        "clippy::all",
        "clippy::restriction",
        "clippy::suspicious",
        "clippy::unwrap_used",
        "clippy::panic",
        "clippy::dbg_macro",
        "clippy::todo",
        "clippy::unimplemented",
        "clippy::await_holding_lock",
    ];
    let mut violations = Vec::new();
    let mut idx = 0usize;
    while idx < prod_bytes.len() {
        if prod_bytes[idx] == b'#' {
            if let Some((attr_end, is_inner, compact_attr)) =
                parse_attr_end_with_kind(prod_bytes, idx)
            {
                let mut cursor = attr_end;
                while let Some((next_end, _)) = parse_outer_attr_end(prod_bytes, skip_ws(prod_bytes, cursor)) {
                    cursor = next_end;
                }
                let target_kw = peek_annotated_item_keyword(prod_bytes, cursor);
                let wrapped = format!("[{compact_attr}]");
                let bytes = wrapped.as_bytes();
                for kind in ["allow(", "expect("] {
                    let mut search_from = 0usize;
                    while let Some(rel_idx) = wrapped[search_from..].find(kind) {
                        let start = search_from + rel_idx;
                        let before = start.checked_sub(1).and_then(|i| bytes.get(i).copied());
                        let args_start = start + kind.len();
                        if matches!(before, Some(b'[' | b',')) {
                            let mut depth = 1usize;
                            let mut pos = args_start;
                            while pos < bytes.len() && depth > 0 {
                                match bytes[pos] {
                                    b'(' => depth += 1,
                                    b')' => depth -= 1,
                                    _ => {}
                                }
                                pos += 1;
                            }
                            if depth == 0 && pos > args_start {
                                let inner = &wrapped[args_start..pos - 1];
                                let mut item_start = 0usize;
                                let mut nested = 0usize;
                                let inner_bytes = inner.as_bytes();
                                for i in 0..=inner_bytes.len() {
                                    let at_sep = if i == inner_bytes.len() {
                                        true
                                    } else {
                                        match inner_bytes[i] {
                                            b'(' => {
                                                nested += 1;
                                                false
                                            }
                                            b')' => {
                                                nested = nested.saturating_sub(1);
                                                false
                                            }
                                            b',' if nested == 0 => true,
                                            _ => false,
                                        }
                                    };
                                    if at_sep {
                                        let item = inner[item_start..i].trim();
                                        let is_scoped_reasoned_expect = kind == "expect("
                                            && item == "clippy::expect_used"
                                            && !is_inner
                                            && !matches!(
                                                target_kw,
                                                "mod" | "impl" | "trait" | "fn"
                                            )
                                            && has_nonempty_reason_in_raw_attr(
                                                &raw_src[idx..attr_end],
                                            );
                                        if FORBIDDEN_LINTS.contains(&item)
                                            || (item == "clippy::expect_used"
                                                && !is_scoped_reasoned_expect)
                                        {
                                            let prefix = if is_inner { "#![" } else { "#[" };
                                            violations.push(format!(
                                                "{norm_path}: disallowed production lint suppression `{prefix}{kind}{item})]`"
                                            ));
                                        }
                                        item_start = i + 1;
                                    }
                                }
                            }
                        }
                        search_from = args_start;
                    }
                }
                idx = attr_end;
                continue;
            }
        }
        idx += 1;
    }
    violations
}

fn find_supplementary_emoji_violations(rel_path: &str, raw_src: &str) -> Vec<String> {
    let norm_path = rel_path.replace('\\', "/");
    if is_pure_test_module_path(&norm_path) {
        return Vec::new();
    }
    let mut violations = Vec::new();
    for (idx, line) in raw_src.lines().enumerate() {
        if let Some(ch) = line
            .chars()
            .find(|&c| ('\u{1F300}'..='\u{1FAFF}').contains(&c))
        {
            violations.push(format!(
                "{norm_path}:{} supplementary emoji `{ch}` disallowed in source files",
                idx + 1
            ));
        }
    }
    violations
}

fn collect_crate_production_rs_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut rs_files = Vec::new();
    let crates_dir = root.join("crates");
    for entry in fs::read_dir(&crates_dir).expect("crates/ directory must exist") {
        let entry = entry.expect("crate dir entry must be readable");
        let crate_path = entry.path();
        let src_dir = crate_path.join("src");
        if src_dir.is_dir() {
            collect_files_with_extensions(&src_dir, &["rs"], &mut rs_files);
        }
        let build_rs = crate_path.join("build.rs");
        if build_rs.is_file() {
            rs_files.push(build_rs);
        }
    }
    let mut out: Vec<(String, PathBuf)> = rs_files
        .into_iter()
        .map(|abs| {
            let rel = abs
                .strip_prefix(root)
                .expect("crate file must sit under workspace root")
                .to_string_lossy()
                .replace('\\', "/");
            (rel, abs)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn crate_dependency_layers_are_strictly_bounded() {
    let root = workspace_root();
    let crates_dir = root.join("crates");
    let allowed = allowed_crate_layers();

    let mut discovered = BTreeSet::new();
    for entry in fs::read_dir(&crates_dir).expect("crates/ directory must exist") {
        let entry = entry.expect("crate dir entry must be readable");
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let crate_name = entry
            .file_name()
            .into_string()
            .expect("crate directory name must be valid UTF-8");
        discovered.insert(crate_name.clone());

        let allowed_deps = allowed.get(crate_name.as_str()).unwrap_or_else(|| {
            panic!(
                "Unlisted crate '{crate_name}' in crates/. Register its layer explicitly in allowed_crate_layers()."
            )
        });

        let cargo_toml = fs::read_to_string(path.join("Cargo.toml"))
            .unwrap_or_else(|e| panic!("failed to read crates/{crate_name}/Cargo.toml: {e}"));
        let actual_deps = parse_internal_deps(&cargo_toml);

        for dep in &actual_deps {
            assert!(
                allowed_deps.contains(dep.as_str()),
                "Layer violation: crate '{crate_name}' depends on '{dep}', which is outside its allowed layer {allowed_deps:?}"
            );
        }
    }

    let expected_crates: BTreeSet<String> = allowed.keys().map(|s| (*s).to_string()).collect();
    assert_eq!(discovered, expected_crates, "workspace crates mismatch");

    let root_cargo = fs::read_to_string(root.join("Cargo.toml"))
        .expect("root Cargo.toml must exist");
    let workspace_members = parse_workspace_members(&root_cargo);
    assert_eq!(
        workspace_members, discovered,
        "root Cargo.toml [workspace] members must match crates/"
    );
}

#[test]
fn all_workspace_crates_enable_guardrail_lints() {
    let root = workspace_root();
    let root_cargo = fs::read_to_string(root.join("Cargo.toml"))
        .expect("root Cargo.toml must exist");
    for required_deny in [
        "dbg_macro",
        "todo",
        "unimplemented",
        "await_holding_lock",
    ] {
        let has_deny = root_cargo.lines().any(|raw| {
            let line = strip_toml_comment(raw).trim();
            line.split_once('=').is_some_and(|(lhs, rhs)| {
                lhs.trim() == required_deny && rhs.trim().trim_matches('"') == "deny"
            })
        });
        assert!(
            has_deny,
            "root Cargo.toml [workspace.lints.clippy] must deny `{required_deny}`"
        );
    }

    let crates_dir = root.join("crates");

    for entry in fs::read_dir(&crates_dir).expect("crates/ directory must exist") {
        let entry = entry.expect("crate dir entry must be readable");
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // Exemption: `mehh-search` carries its upstream member-local
        // `[lints.clippy]` table instead of inheriting workspace lints
        // (inheriting breaks on upstream `unwrap` density). Its own
        // check/clippy/test suites are part of the workspace gate.
        if entry.file_name() == "mehh-search" {
            continue;
        }
        let cargo_path = path.join("Cargo.toml");
        let cargo_toml = fs::read_to_string(&cargo_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", cargo_path.display()));
        assert!(
            has_lints_configured(&cargo_toml),
            "{} must inherit `[lints] workspace = true`",
            cargo_path.display()
        );
    }
}

#[test]
fn workspace_source_files_have_no_utf8_bom() {
    let root = workspace_root();
    let mut files = Vec::new();
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        "clippy.toml",
        "deny.toml",
        "AGENTS.md",
        "README.md",
    ] {
        let p = root.join(rel);
        if p.exists() {
            files.push(p);
        }
    }
    let workflows = root.join(".github").join("workflows");
    if workflows.is_dir() {
        collect_files_with_extensions(&workflows, &["yml", "yaml"], &mut files);
    }
    let agents_dir = root.join(".agents");
    if agents_dir.is_dir() {
        collect_files_with_extensions(&agents_dir, &["md", "py"], &mut files);
    }
    collect_files_with_extensions(&root.join("crates"), &["rs", "toml"], &mut files);

    let mut bom_files = Vec::new();
    for file in files {
        let bytes = fs::read(&file)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", file.display()));
        if has_utf8_bom(&bytes) {
            bom_files.push(file);
        }
    }
    assert!(
        bom_files.is_empty(),
        "UTF-8 BOM detected in files: {bom_files:?}"
    );
}

#[test]
fn agents_md_has_no_stale_references_and_stays_compact() {
    let root = workspace_root();
    let agents_md = fs::read_to_string(root.join("AGENTS.md"))
        .expect("AGENTS.md must exist at workspace root");
    let stale = find_stale_agents_tokens(&agents_md);
    assert!(
        stale.is_empty(),
        "AGENTS.md contains stale or pruned doc references: {stale:?}"
    );
    assert!(
        agents_md.len() <= AGENTS_MD_MAX_BYTES,
        "AGENTS.md must remain compact (<= {AGENTS_MD_MAX_BYTES} B), got {} B",
        agents_md.len()
    );
    let line_count = agents_md.lines().filter(|l| !l.trim().is_empty()).count();
    assert!(
        line_count <= AGENTS_MD_MAX_NONEMPTY_LINES,
        "AGENTS.md must remain compact (<= {AGENTS_MD_MAX_NONEMPTY_LINES} non-empty lines), got {line_count}"
    );
    let missing: Vec<_> = extract_repo_paths_from_markdown(&agents_md)
        .into_iter()
        .filter(|rel| !root.join(rel).exists())
        .collect();
    assert!(
        missing.is_empty(),
        "AGENTS.md references non-existent paths: {missing:?}"
    );
}

fn assert_workflow_enforces_guard(workflow_rel_path: &str, workflow_yml: &str, require_deny: bool) {
    if require_deny {
        assert!(
            workflow_yml
                .lines()
                .any(|l| !l.trim_start().starts_with('#') && l.contains("cargo-deny-action")),
            "{workflow_rel_path} must enforce active 'cargo-deny-action' step"
        );
    }
    assert!(
        workflow_yml.contains("cargo test --locked --workspace"),
        "{workflow_rel_path} must run `cargo test --locked --workspace`"
    );
    assert!(
        workflow_yml.contains("cargo clippy --locked --workspace --all-targets -- -D warnings"),
        "{workflow_rel_path} must run `cargo clippy --locked --workspace --all-targets -- -D warnings`"
    );
    assert!(
        !has_multiline_cargo_run_block(workflow_yml),
        "{workflow_rel_path} must not run cargo commands inside multi-line `run: |` blocks (Windows pwsh masks earlier failures)"
    );
}

fn has_workspace_clippy_deny_lints(cargo_toml: &str, required: &[&str]) -> bool {
    let mut section = String::new();
    let mut found = BTreeSet::new();

    for raw_line in cargo_toml.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line.to_string();
            continue;
        }
        if section == "[workspace.lints.clippy]" {
            if let Some((lhs, rhs)) = line.split_once('=') {
                if rhs.trim() == "\"deny\"" {
                    found.insert(lhs.trim().to_string());
                }
            }
        }
    }

    required.iter().all(|lint| found.contains(*lint))
}

#[test]
fn ci_enforces_production_unwrap_and_panic_guard() {
    let root = workspace_root();
    let root_cargo = fs::read_to_string(root.join("Cargo.toml"))
        .expect("root Cargo.toml must exist");
    assert!(
        has_workspace_clippy_deny_lints(&root_cargo, &["unwrap_used", "expect_used", "panic"]),
        "Cargo.toml [workspace.lints.clippy] must set unwrap_used, expect_used, and panic to \"deny\""
    );
    let ci_yml = fs::read_to_string(root.join(".github").join("workflows").join("ci.yml"))
        .expect(".github/workflows/ci.yml must exist");
    assert_workflow_enforces_guard(".github/workflows/ci.yml", &ci_yml, true);
    let macos_yml = fs::read_to_string(root.join(".github").join("workflows").join("macos.yml"))
        .expect(".github/workflows/macos.yml must exist");
    assert_workflow_enforces_guard(".github/workflows/macos.yml", &macos_yml, false);
}

fn find_sse_driver_violations(rel_path: &str, raw_src: &str) -> Vec<String> {
    let norm = rel_path.replace('\\', "/");
    if !norm.starts_with("crates/mehh-ai/src/")
        || matches!(
            norm.as_str(),
            "crates/mehh-ai/src/sse.rs" | "crates/mehh-ai/src/sse_driver.rs"
        )
    {
        return Vec::new();
    }
    let prod = strip_non_code_and_cfg_test(raw_src);
    if contains_token_bounded(&prod, "SseParser", false) {
        vec![format!(
            "{norm}: instantiate SSE streams via `crate::sse_driver::run_sse_http_stream` instead of direct `SseParser`"
        )]
    } else {
        Vec::new()
    }
}

#[test]
fn production_sse_streams_use_shared_driver() {
    let root = workspace_root();
    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        let src = fs::read_to_string(&abs)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        violations.extend(find_sse_driver_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Provider SSE stream loop duplication detected:\n{}",
        violations.join("\n")
    );
}

fn has_env_lock_acquisition(code: &str) -> bool {
    let bytes = code.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    while i < n {
        if is_ident_byte(bytes[i]) && (i == 0 || !is_ident_byte(bytes[i - 1])) {
            let (word, next) = read_word(bytes, i);
            if word.ends_with("_LOCK")
                || word.ends_with("_MUTEX")
                || matches!(word, "env_lock" | "isolate")
            {
                return true;
            }
            i = next;
            continue;
        }
        i += 1;
    }
    false
}

fn find_fn_item_spans(
    code_buf: &[u8],
) -> (Vec<(Option<String>, usize, usize, bool, bool)>, Vec<(usize, usize)>) {
    let n = code_buf.len();
    let mut drop_ranges: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < n {
        if is_ident_byte(code_buf[i]) && (i == 0 || !is_ident_byte(code_buf[i - 1])) {
            let (word, next) = read_word(code_buf, i);
            if word == "impl" {
                let end = find_annotated_node_end(code_buf, i);
                let mut scan = next;
                while scan < end && code_buf[scan] != b'{' {
                    if is_ident_byte(code_buf[scan])
                        && (scan == 0 || !is_ident_byte(code_buf[scan - 1]))
                    {
                        let (w, wn) = read_word(code_buf, scan);
                        if w == "Drop" {
                            drop_ranges.push((i, end));
                            break;
                        }
                        scan = wn;
                        continue;
                    }
                    scan += 1;
                }
            }
            i = next;
            continue;
        }
        i += 1;
    }

    let mut fns = Vec::new();
    let mut seen_starts = BTreeSet::new();
    let mut cursor = 0usize;
    while cursor < n {
        if code_buf[cursor] == b'#' {
            if let Some((mut attr_end, compact)) = parse_outer_attr_end(code_buf, cursor) {
                let mut is_test = compact == "test" || compact.ends_with("::test");
                loop {
                    let ws = skip_ws(code_buf, attr_end);
                    if let Some((next_end, next_compact)) = parse_outer_attr_end(code_buf, ws) {
                        if next_compact == "test" || next_compact.ends_with("::test") {
                            is_test = true;
                        }
                        attr_end = next_end;
                    } else {
                        attr_end = ws;
                        break;
                    }
                }
                if peek_annotated_item_keyword(code_buf, attr_end) == "fn" {
                    let fn_end = find_annotated_node_end(code_buf, attr_end);
                    let mut p = attr_end;
                    let mut fn_name = None;
                    while p < fn_end {
                        if is_ident_byte(code_buf[p])
                            && (p == 0 || !is_ident_byte(code_buf[p - 1]))
                        {
                            let (w, wn) = read_word(code_buf, p);
                            if w == "fn" {
                                let ns = skip_ws(code_buf, wn);
                                let (name, _) = read_word(code_buf, ns);
                                if !name.is_empty() {
                                    fn_name = Some(name.to_string());
                                }
                                seen_starts.insert(p);
                                break;
                            }
                            p = wn;
                            continue;
                        }
                        p += 1;
                    }
                    let in_drop = drop_ranges.iter().any(|&(s, e)| attr_end >= s && fn_end <= e);
                    fns.push((fn_name, cursor, fn_end, is_test, in_drop));
                }
                cursor = attr_end;
                continue;
            }
        }
        if is_ident_byte(code_buf[cursor]) && (cursor == 0 || !is_ident_byte(code_buf[cursor - 1])) {
            let (w, wn) = read_word(code_buf, cursor);
            if w == "fn" && !seen_starts.contains(&cursor) {
                let ns = skip_ws(code_buf, wn);
                let (name, _) = read_word(code_buf, ns);
                let fn_end = find_annotated_node_end(code_buf, cursor);
                let in_drop = drop_ranges.iter().any(|&(s, e)| cursor >= s && fn_end <= e);
                fns.push((
                    (!name.is_empty()).then(|| name.to_string()),
                    cursor,
                    fn_end,
                    false,
                    in_drop,
                ));
                seen_starts.insert(cursor);
            }
            cursor = wn;
            continue;
        }
        cursor += 1;
    }
    (fns, drop_ranges)
}

fn find_test_env_mutation_violations(rel_path: &str, raw_src: &str) -> Vec<String> {
    let norm = rel_path.replace('\\', "/");
    if norm == "crates/mehh-cli/tests/workspace_guardrails.rs" {
        return Vec::new();
    }
    let code_buf = blank_comments_and_literals(raw_src);
    let code = String::from_utf8_lossy(&code_buf);
    if !contains_token_bounded(&code, "set_var", false)
        && !contains_token_bounded(&code, "remove_var", false)
    {
        return Vec::new();
    }

    let (fn_spans, drop_ranges) = find_fn_item_spans(&code_buf);
    let mut unguarded_helpers: Vec<String> = Vec::new();
    for (name_opt, start, end, is_test, in_drop) in &fn_spans {
        if *is_test || *in_drop {
            continue;
        }
        let body = &code[*start..*end];
        if contains_token_bounded(body, "set_var", false)
            || contains_token_bounded(body, "remove_var", false)
        {
            let helper_self_guarded =
                has_env_lock_acquisition(body) || contains_token_bounded(body, "MutexGuard", false);
            if !helper_self_guarded {
                if let Some(name) = name_opt {
                    unguarded_helpers.push(name.clone());
                }
            }
        }
    }

    let mut violations = Vec::new();
    let mut checked_any_test = false;
    for (name_opt, start, end, is_test, in_drop) in &fn_spans {
        let fn_code = &code[*start..*end];
        if *is_test {
            let direct_mut = contains_token_bounded(fn_code, "set_var", false)
                || contains_token_bounded(fn_code, "remove_var", false);
            let calls_unguarded_helper = unguarded_helpers
                .iter()
                .any(|h| contains_token_bounded(fn_code, h, false));
            if direct_mut || calls_unguarded_helper {
                checked_any_test = true;
                if !has_env_lock_acquisition(fn_code) {
                    let label = name_opt.as_deref().unwrap_or("<test>");
                    violations.push(format!(
                        "{norm} ({label}): mutates process env without acquiring an env lock (`*_LOCK`/`*_MUTEX`)"
                    ));
                }
            }
        }
        if !*in_drop
            && norm.starts_with("crates/mehh-coding-agent/src/")
            && norm != "crates/mehh-coding-agent/src/lib.rs"
            && contains_token_bounded(fn_code, "set_var", false)
        {
            let fn_raw = &raw_src[*start..*end];
            if contains_set_var_of_home_key(*start, fn_code, fn_raw, &drop_ranges) {
                let label = name_opt.as_deref().unwrap_or("<fn>");
                violations.push(format!(
                    "{norm} ({label}): mutates `HOME`/`USERPROFILE` directly; use `crate::HomeGuard::enter` so `HOMEDRIVE`/`HOMEPATH` are also isolated"
                ));
            }
        }
    }

    if !checked_any_test && !has_env_lock_acquisition(&code) {
        violations.push(format!(
            "{norm}: mutates process env without an env lock (`*_LOCK`/`*_MUTEX`)"
        ));
    }

    violations
}

fn contains_set_var_of_home_key(
    fn_offset: usize,
    fn_code: &str,
    fn_raw: &str,
    drop_ranges: &[(usize, usize)],
) -> bool {
    let bytes = fn_code.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = fn_code[search_from..].find("set_var") {
        let start = search_from + rel;
        let end = start + "set_var".len();
        let abs_pos = fn_offset + start;
        let inside_drop = drop_ranges.iter().any(|&(s, e)| abs_pos >= s && abs_pos < e);
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if !inside_drop && left_ok && right_ok {
            let paren = skip_ws(bytes, end);
            if paren < bytes.len() && bytes[paren] == b'(' {
                let mut depth = 1usize;
                let mut p = paren + 1;
                while p < bytes.len() && depth > 0 {
                    match bytes[p] {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        b',' if depth == 1 => break,
                        _ => {}
                    }
                    p += 1;
                }
                let first_arg_raw = fn_raw[paren + 1..p].trim();
                if first_arg_raw == "\"HOME\"" || first_arg_raw == "\"USERPROFILE\"" {
                    return true;
                }
            }
        }
        search_from = end;
    }
    false
}

#[test]
fn test_env_mutations_use_guarded_helpers() {
    let root = workspace_root();
    let mut rs_files = Vec::new();
    collect_files_with_extensions(&root.join("crates"), &["rs"], &mut rs_files);

    let mut violations = Vec::new();
    for abs in rs_files {
        let rel = abs
            .strip_prefix(&root)
            .unwrap_or(&abs)
            .to_string_lossy()
            .replace('\\', "/");
        let src = fs::read_to_string(&abs)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        violations.extend(find_test_env_mutation_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Unguarded test env mutations detected:\n{}",
        violations.join("\n")
    );
}

#[test]
fn dc_env_home_guard_required() {
    let locked_direct_home_write = r#"
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[test]
fn writes_home() {
    let _g = ENV_LOCK.lock().unwrap();
    unsafe { std::env::set_var("HOME", "/tmp/fake"); }
}
"#;
    assert_eq!(
        find_test_env_mutation_violations(
            "crates/mehh-coding-agent/src/settings.rs",
            locked_direct_home_write,
        )
        .len(),
        1
    );

    let with_home_guard = r#"
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[test]
fn uses_home_guard() {
    let _g = ENV_LOCK.lock().unwrap();
    let _h = crate::HomeGuard::enter(std::path::Path::new("/tmp/fake"));
}
"#;
    assert!(find_test_env_mutation_violations(
        "crates/mehh-coding-agent/src/settings.rs",
        with_home_guard,
    )
    .is_empty());
}

#[test]
fn dc_env_provider_helper_requires_lock() {
    let unlocked_provider_helper_call = r#"
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn set_provider_env() {
    unsafe { std::env::set_var("OPENAI_API_KEY", "test"); }
}
#[test]
fn calls_helper_unlocked() {
    set_provider_env();
}
"#;
    assert_eq!(
        find_test_env_mutation_violations(
            "crates/mehh-cli/src/bootstrap.rs",
            unlocked_provider_helper_call,
        )
        .len(),
        1
    );

    let locked_provider_helper_call = r#"
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn set_provider_env() {
    unsafe { std::env::set_var("OPENAI_API_KEY", "test"); }
}
#[test]
fn calls_helper_locked() {
    let _g = ENV_LOCK.lock().unwrap();
    set_provider_env();
}
"#;
    assert!(find_test_env_mutation_violations(
        "crates/mehh-cli/src/bootstrap.rs",
        locked_provider_helper_call,
    )
    .is_empty());
}

#[test]
fn production_bom_stripping_uses_shared_helper() {
    let root = workspace_root();
    for allowed in ALLOWED_MANUAL_BOM_STRIP_FILES {
        assert!(
            root.join(allowed).is_file(),
            "allowlisted BOM module does not exist: {allowed}"
        );
    }
    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        let src = fs::read_to_string(&abs)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        violations.extend(find_duplicate_bom_strip_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Duplicate UTF-8 BOM stripping detected in production code:\n{}",
        violations.join("\n")
    );
}

#[test]
fn production_http_clients_are_centralized_and_hardened() {
    let root = workspace_root();
    for allowed in ALLOWED_HTTP_CLIENT_CONSTRUCTOR_FILES
        .iter()
        .chain(ALLOWED_MEHHSEARCH_HTTP_CLIENT_FILES.iter())
    {
        assert!(
            root.join(allowed).is_file(),
            "allowlisted HTTP client module does not exist: {allowed}"
        );
    }

    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        let src = fs::read_to_string(&abs)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        violations.extend(find_unhardened_http_client_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Unhardened or decentralized HTTP client construction detected:\n{}",
        violations.join("\n")
    );
}

#[test]
fn production_raw_keycode_checks_stay_inside_tui_input_boundary() {
    let root = workspace_root();
    for allowed in ALLOWED_RAW_KEYCODE_FILES {
        assert!(
            root.join(allowed).is_file(),
            "allowlisted raw keycode module does not exist: {allowed}"
        );
    }

    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        let src = fs::read_to_string(&abs)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        violations.extend(find_raw_keycode_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Raw KeyCode/KeyModifiers usage detected outside TUI key normalization boundary:\n{}",
        violations.join("\n")
    );
}

#[test]
fn production_unsafe_is_confined_to_sandbox_with_safety_comments() {
    let root = workspace_root();
    for allowed in ALLOWED_UNSAFE_FFI_FILES {
        assert!(
            root.join(allowed).is_file(),
            "allowlisted FFI module does not exist: {allowed}"
        );
    }
    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        let src = fs::read_to_string(&abs)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        violations.extend(find_unsafe_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Disallowed or undocumented production `unsafe` detected:\n{}",
        violations.join("\n")
    );
}

#[test]
fn production_tui_and_core_crates_avoid_stdout_and_stderr_prints() {
    let root = workspace_root();
    for allowed in ALLOWED_STDOUT_PRINT_FILES {
        assert!(
            root.join(allowed).is_file(),
            "allowlisted stdout module does not exist: {allowed}"
        );
    }
    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        let src = fs::read_to_string(&abs)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        violations.extend(find_stdout_print_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Stdout/stderr prints detected in TUI-reachable/core production code:\n{}",
        violations.join("\n")
    );
}

#[test]
fn pure_test_module_files_are_gated_by_cfg_test() {
    let root = workspace_root();
    let mut ungated = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        if !rel.ends_with("/tests.rs") && !rel.ends_with("_tests.rs") {
            continue;
        }
        let Some(mod_stem) = abs.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        let Some(parent_dir) = abs.parent() else {
            continue;
        };
        let sibling_mod = parent_dir.file_name().and_then(|name| {
            parent_dir
                .parent()
                .map(|gp| gp.join(format!("{}.rs", name.to_string_lossy())))
        });
        let parent_mod = [parent_dir.join("mod.rs"), parent_dir.join("lib.rs")]
            .into_iter()
            .chain(sibling_mod)
            .find(|p| p.is_file());
        let Some(parent_path) = parent_mod else {
            ungated.push(format!("{rel}: missing parent mod.rs, lib.rs, or sibling .rs"));
            continue;
        };
        let parent_src = fs::read_to_string(&parent_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", parent_path.display()));
        let stripped = strip_non_code_and_cfg_test(&parent_src);
        let compact: String = stripped.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let needle = format!("mod{mod_stem};");
        if compact.contains(&needle) {
            ungated.push(format!(
                "{rel}: parent `{}` declares `mod {mod_stem};` without `#[cfg(test)]`",
                parent_path.display()
            ));
        }
    }
    assert!(
        ungated.is_empty(),
        "Pure test module files must be declared behind `#[cfg(test)]`:\n{}",
        ungated.join("\n")
    );
}

#[test]
fn production_code_does_not_silence_guardrail_lints() {
    let root = workspace_root();
    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        let src = fs::read_to_string(&abs)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        violations.extend(find_lint_silencing_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Guardrail lint suppression detected in production code:\n{}",
        violations.join("\n")
    );
}

#[test]
fn crate_sources_have_no_supplementary_emojis() {
    let root = workspace_root();
    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        let src = fs::read_to_string(&abs)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", abs.display()));
        violations.extend(find_supplementary_emoji_violations(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Supplementary emojis detected in crate source files:\n{}",
        violations.join("\n")
    );
}

#[test]
fn helper_detects_upward_or_cross_layer_dependency() {
    let manifest = r#"
[package]
name = "mehh-tools"

[dependencies]
mehh-ai = { workspace = true }
# mehh-tui = { workspace = true }

[target.'cfg(windows)'.dependencies]
mehh-coding-agent.workspace = true

[target.'cfg(unix)'.dependencies.mehh-execpolicy]
workspace = true

[dev-dependencies]
mehh-tui = { workspace = true }
"#;
    let deps = parse_internal_deps(manifest);
    assert_eq!(
        deps,
        BTreeSet::from([
            "mehh-ai".to_string(),
            "mehh-coding-agent".to_string(),
            "mehh-execpolicy".to_string(),
        ])
    );
}

#[test]
fn helper_detects_missing_lints_section() {
    let missing = "[package]\nname = \"mehh-foo\"\n[dependencies]\n";
    assert!(!has_lints_configured(missing));

    let inherited = "[package]\nname = \"mehh-foo\"\n[lints]\nworkspace = true\n";
    assert!(has_lints_configured(inherited));

    let local_only = "[lints.clippy]\ndbg_macro = \"deny\"\n";
    assert!(!has_lints_configured(local_only));
}

#[test]
fn helper_detects_utf8_bom() {
    assert!(has_utf8_bom(b"\xEF\xBB\xBFfn main() {}\n"));
    assert!(!has_utf8_bom(b"fn main() {}\n"));
}

#[test]
fn helper_detects_stale_agents_md_tokens() {
    assert_eq!(
        find_stale_agents_tokens("Run vitest in packages/tui and check biome.json"),
        vec!["packages/tui", "biome.json", "vitest"]
    );
    assert!(find_stale_agents_tokens("Run cargo test -p mehh-cli").is_empty());
}

#[test]
fn helper_extracts_repo_markdown_paths() {
    let sample = "See `crates/mehh-cli/src/main.rs#L656` and `crates/*/Cargo.toml` and `Cargo.toml:10` and `other/file.txt`.";
    assert_eq!(
        extract_repo_paths_from_markdown(sample),
        vec![
            "Cargo.toml".to_string(),
            "crates/mehh-cli/src/main.rs".to_string(),
        ]
    );
}

#[test]
fn helper_strips_comments_strings_and_cfg_test_items() {
    let sample = r##"
// reqwest::Client::new() in line comment
/* nested /* KeyCode::Enter */ block comment */
pub struct Holder<'a> {
    pub name: &'a str,
    #[cfg(test)]
    pub test_client: usize,
}

#[cfg(test)]
pub(crate) use foo::{KeyCode, KeyModifiers};

pub fn prod_fn() -> &'static str {
    let raw = r#"reqwest::Client::new() } KeyCode::Esc"#;
    let ch = '}';
    #[cfg(test)]
    if true {
        let _ = reqwest::Client::new();
    }
    #[cfg(not(test))]
    let kept = 1;
    let _ = (raw, ch, kept);
    "reqwest::get(\"https://example.com\")"
}

#[cfg(test)]
mod tests {
    fn uses_raw() {
        let _ = reqwest::Client::new();
        let _ = KeyCode::Enter;
    }
}
"##;
    let stripped = strip_non_code_and_cfg_test(sample);
    assert!(
        !stripped.contains("reqwest::Client::new"),
        "comments, strings, and #[cfg(test)] items must be stripped: {stripped}"
    );
    assert!(
        !stripped.contains("KeyCode"),
        "#[cfg(test)] use and test module must be stripped: {stripped}"
    );
    assert!(
        stripped.contains("pub fn prod_fn()") && stripped.contains("let kept = 1;"),
        "production code and #[cfg(not(test))] items must be preserved: {stripped}"
    );
    assert_eq!(
        stripped.lines().count(),
        sample.lines().count(),
        "line numbers must stay 1-to-1 after stripping"
    );
}

#[test]
fn helper_detects_unhardened_http_client_construction() {
    let bad_tool = r#"
use reqwest::Client;
pub fn fetch() {
    let _c = Client::new();
    let _b = reqwest::Client::builder().build();
    let _g = reqwest::get("https://example.com");
}
"#;
    let violations = find_unhardened_http_client_violations("crates/mehh-tools/src/foo.rs", bad_tool);
    assert_eq!(violations.len(), 3, "expected 3 violations, got {violations:?}");

    let benign_other_client = r#"
pub struct McpClient;
impl McpClient { pub fn new() -> Self { Self } }
pub fn connect() -> McpClient { McpClient::new() }
#[cfg(test)]
mod tests {
    fn ok_in_tests() { let _ = reqwest::Client::new(); }
}
"#;
    assert_eq!(
        find_unhardened_http_client_violations("crates/mehh-mcp/src/client.rs", benign_other_client),
        Vec::<String>::new()
    );

    let weakened_allowed_file = r#"
pub fn build_safe_http_client() -> reqwest::Client {
    reqwest::Client::builder().build().unwrap()
}
"#;
    let weakened = find_unhardened_http_client_violations(
        "crates/mehh-ai/src/http_safety.rs",
        weakened_allowed_file,
    );
    assert!(
        !weakened.is_empty(),
        "allowed constructor module missing redirect::Policy::none() and SafeDnsResolver must fail"
    );

    // Mehhsearch allowlisted files are capped, not blanket-exempt: a builder
    // beyond the per-file budget, or a banned constructor form inside an
    // allowed file, must fail.
    let one_builder = r#"
pub fn build() -> reqwest::Client {
    reqwest::Client::builder().build().unwrap()
}
"#;
    assert_eq!(
        find_unhardened_http_client_violations(
            "crates/mehh-search/src/research/planner.rs",
            one_builder
        ),
        Vec::<String>::new()
    );

    let two_builders = r#"
pub fn a() -> reqwest::Client { reqwest::Client::builder().build().unwrap() }
pub fn b() -> reqwest::Client { reqwest::Client::builder().build().unwrap() }
"#;
    assert!(
        !find_unhardened_http_client_violations(
            "crates/mehh-search/src/research/planner.rs",
            two_builders
        )
        .is_empty(),
        "second HTTP client builder in an allowlisted Mehhsearch file must fail"
    );

    // direct.rs carries the async builder plus the blocking builder (budget 2).
    let direct_two_builders = r#"
pub fn a() { let _ = reqwest::Client::builder().build(); }
pub fn b() { let _ = reqwest::blocking::Client::builder().build(); }
"#;
    assert_eq!(
        find_unhardened_http_client_violations(
            "crates/mehh-search/src/fetch/direct.rs",
            direct_two_builders
        ),
        Vec::<String>::new()
    );
    let direct_three_builders = format!(
        "{direct_two_builders}\npub fn c() {{ let _ = reqwest::Client::builder().build(); }}"
    );
    assert!(
        !find_unhardened_http_client_violations(
            "crates/mehh-search/src/fetch/direct.rs",
            &direct_three_builders
        )
        .is_empty(),
        "third HTTP client builder in an allowlisted Mehhsearch file must fail"
    );

    for banned_src in [
        "pub fn f() { let _ = reqwest::Client::new(); }",
        "pub fn f() { let _ = reqwest::Client::default(); }",
        "pub fn f() { let _ = reqwest::get(\"https://example.com\"); }",
        "pub fn f() { let _ = Client::new(); }",
        "pub fn f() { let _ = Client::builder().build(); }",
    ] {
        assert!(
            !find_unhardened_http_client_violations(
                "crates/mehh-search/src/network.rs",
                banned_src
            )
            .is_empty(),
            "banned constructor in an allowlisted Mehhsearch file must fail: {banned_src}"
        );
    }
}

#[test]
fn helper_detects_raw_keycode_checks_outside_tui_input_boundary() {
    let bad_handler = r#"
use crossterm::event::{KeyCode, KeyModifiers};
pub fn on_key(k: KeyCode, m: KeyModifiers) -> bool {
    matches!(k, KeyCode::Enter) && m.contains(KeyModifiers::CONTROL)
}
"#;
    let violations = find_raw_keycode_violations(
        "crates/mehh-coding-agent/src/interactive/events/input.rs",
        bad_handler,
    );
    assert!(
        !violations.is_empty(),
        "raw KeyCode/KeyModifiers outside mehh-tui input boundary must be flagged"
    );

    assert_eq!(
        find_raw_keycode_violations("crates/mehh-tui/src/keys.rs", bad_handler),
        Vec::<String>::new()
    );
    assert_eq!(
        find_raw_keycode_violations("crates/mehh-tui/src/paste_burst.rs", bad_handler),
        Vec::<String>::new()
    );
    assert_eq!(
        find_raw_keycode_violations(
            "crates/mehh-coding-agent/src/interactive/tests.rs",
            bad_handler
        ),
        Vec::<String>::new()
    );
}

#[test]
fn guardrails_handle_escaped_quote_char_literal_and_cfg_all_test() {
    let char_and_client = r#"
const CHARS: [char; 2] = ['\'', '"'];
pub fn f() { let _ = reqwest::Client::new(); }
"#;
    let stripped = strip_non_code_and_cfg_test(char_and_client);
    assert!(
        stripped.contains("reqwest::Client::new()"),
        "escaped char literal '\\'' must not corrupt subsequent quote scanning: {stripped}"
    );

    let cfg_all_test = r#"
#[cfg(all(test, unix))]
fn helper() { let _ = reqwest::Client::new(); }
#[cfg(all(unix, test))]
fn helper2() { let _ = reqwest::Client::new(); }
"#;
    assert_eq!(
        find_unhardened_http_client_violations("crates/mehh-mcp/src/client.rs", cfg_all_test),
        Vec::<String>::new(),
        "#[cfg(all(test, ...))] items must be excluded as test-only code"
    );

    let cfg_not_and_any = r#"
#[cfg(not(test))]
fn prod1() { let _ = reqwest::Client::new(); }
#[cfg(any(test, feature = "x"))]
fn prod2() { let _ = reqwest::Client::new(); }
"#;
    let violations =
        find_unhardened_http_client_violations("crates/mehh-mcp/src/client.rs", cfg_not_and_any);
    assert_eq!(
        violations.len(),
        2,
        "cfg(not(test)) and cfg(any(test, ...)) still run in non-test builds and must be checked: {violations:?}"
    );
}

#[test]
fn helper_enforces_new_workspace_guardrails() {
    assert!(has_multiline_cargo_run_block("      - run: |\n          cargo check\n"));
    assert!(!has_multiline_cargo_run_block("      - run: cargo check\n"));

    let bad_unsafe = "pub fn f() { unsafe { std::ptr::null::<u8>().read(); } }";
    assert_eq!(find_unsafe_violations("crates/mehh-tools/src/foo.rs", bad_unsafe).len(), 1);
    assert_eq!(find_unsafe_violations("crates/mehh-sandbox/src/win.rs", bad_unsafe).len(), 1);
    let ok_sandbox_unsafe = "// SAFETY: valid pointer\npub fn f() { unsafe { std::ptr::null::<u8>().read(); } }";
    assert!(find_unsafe_violations("crates/mehh-sandbox/src/win.rs", ok_sandbox_unsafe).is_empty());

    let bad_print = "pub fn warn() { eprintln!(\"oops\"); }";
    assert_eq!(find_stdout_print_violations("crates/mehh-tools/src/foo.rs", bad_print).len(), 1);
    assert!(find_stdout_print_violations("crates/mehh-cli/src/main.rs", bad_print).is_empty());

    let bad_allow = "#[allow(clippy::unwrap_used)]\npub fn x() {}";
    assert_eq!(find_lint_silencing_violations("crates/mehh-ai/src/x.rs", bad_allow).len(), 1);
    let bad_multi_allow = "#[allow(dead_code, clippy::unwrap_used)]\npub fn x2() {}";
    assert_eq!(find_lint_silencing_violations("crates/mehh-ai/src/x2.rs", bad_multi_allow).len(), 1);
    let bad_expect = "#![expect(clippy::panic, reason = \"no\")]\npub fn x3() {}";
    assert_eq!(find_lint_silencing_violations("crates/mehh-ai/src/x3.rs", bad_expect).len(), 1);

    let bad_emoji = "// \u{1F680} launch\npub fn y() {}";
    assert_eq!(find_supplementary_emoji_violations("crates/mehh-ai/src/y.rs", bad_emoji).len(), 1);

    let dup_bom = "pub fn parse(s: &str) -> &str { s.strip_prefix('\\u{feff}').unwrap_or(s) }";
    assert_eq!(
        find_duplicate_bom_strip_violations("crates/mehh-tools/src/core/fs.rs", dup_bom).len(),
        1
    );
    assert!(
        find_duplicate_bom_strip_violations("crates/mehh-ai/src/unicode.rs", dup_bom).is_empty()
    );
}

#[test]
fn guardrails_block_bypasses_found_in_area1_audit() {
    // 1. #[cfg(test)] brace-delimited macro must NOT blind remaining production code.
    let cfg_macro_followed_by_prod = r#"
#[cfg(test)]
thread_local! {
    static TEST_ONLY: usize = 0;
}

pub fn prod_after_macro() {
    unsafe { std::ptr::null::<u8>().read(); }
}
"#;
    assert_eq!(
        find_unsafe_violations("crates/mehh-tools/src/foo.rs", cfg_macro_followed_by_prod).len(),
        1,
        "brace macro under #[cfg(test)] must stop stripping at closing brace"
    );

    // 2. Non-sandbox FFI allowlist file must still have `// SAFETY:` comments, not bare string literals.
    let undocumented_ffi = "pub fn f() { unsafe { std::ptr::null::<u8>().read(); } }";
    assert_eq!(
        find_unsafe_violations("crates/mehh-coding-agent/src/settings.rs", undocumented_ffi).len(),
        1
    );
    let fake_safety_string = "const S: &str = \"SAFETY: ignored\";\npub fn f() { unsafe { } }";
    assert_eq!(
        find_unsafe_violations("crates/mehh-coding-agent/src/settings.rs", fake_safety_string).len(),
        1
    );

    // 3. Multiline HTTP client calls and secondary builders inside http_safety.rs must be caught.
    let multiline_client = "pub fn f() {\n    let _ = reqwest::Client\n        ::builder().build();\n}";
    assert_eq!(
        find_unhardened_http_client_violations("crates/mehh-tools/src/foo.rs", multiline_client).len(),
        1
    );
    let two_builders = r#"
pub fn a() {
    let _ = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(SafeDnsResolver::new(DnsPolicy::PublicOnly)))
        .no_proxy();
}
pub fn b() {
    let _ = reqwest::Client::builder().build();
}
"#;
    assert_eq!(
        find_unhardened_http_client_violations("crates/mehh-ai/src/http_safety.rs", two_builders).len(),
        1
    );

    // 4. Lint group suppressions (`clippy::restriction`, `clippy::suspicious`) must be blocked.
    assert_eq!(
        find_lint_silencing_violations(
            "crates/mehh-ai/src/x.rs",
            "#[allow(clippy::restriction)]\npub fn f() {}"
        )
        .len(),
        1
    );
    assert_eq!(
        find_lint_silencing_violations(
            "crates/mehh-ai/src/x.rs",
            "#[allow(clippy::suspicious)]\npub fn f() {}"
        )
        .len(),
        1
    );

    // 5. Same-line stdout macro after helper macro and whitespace before `!` must be caught.
    assert_eq!(
        find_stdout_print_violations(
            "crates/mehh-tools/src/foo.rs",
            "pub fn f() { my_println!(); println!(\"leak\"); }"
        )
        .len(),
        1
    );
    assert_eq!(
        find_stdout_print_violations("crates/mehh-tools/src/foo.rs", "pub fn f() { println !(\"x\"); }")
            .len(),
        1
    );

    // 6. Renamed package dependencies and build-dependencies must be caught in layer parsing.
    let renamed_manifest = r#"
[package]
name = "mehh-tools"

[dependencies]
alias = { package = "mehh-tui", version = "0.1.0" }

[build-dependencies]
mehh-coding-agent = { workspace = true }

[dependencies.other_alias]
package = "mehh-cli"
path = "../mehh-cli"
"#;
    assert_eq!(
        parse_internal_deps(renamed_manifest),
        BTreeSet::from([
            "mehh-tui".to_string(),
            "mehh-coding-agent".to_string(),
            "mehh-cli".to_string(),
        ])
    );

    // 7. Multiline `run: |` cargo invocations with env prefixes must still be rejected.
    assert!(has_multiline_cargo_run_block(
        "      - run: |\n          RUSTFLAGS=-Dwarnings cargo test\n"
    ));

    // 8. Inner `#![expect(clippy::expect_used)]`, empty `reason = ""`, and fn-level `#[expect(clippy::expect_used)]` must fail.
    assert_eq!(
        find_lint_silencing_violations(
            "crates/mehh-ai/src/x.rs",
            "#![expect(clippy::expect_used, reason = \"global\")]\npub fn f() {}"
        )
        .len(),
        1
    );
    assert_eq!(
        find_lint_silencing_violations(
            "crates/mehh-ai/src/x.rs",
            "#[expect(clippy::expect_used, reason = \"\")]\nstatic RE: usize = 0;"
        )
        .len(),
        1
    );
    assert_eq!(
        find_lint_silencing_violations(
            "crates/mehh-ai/src/x.rs",
            "#[expect(clippy::expect_used, reason = \"whole fn\")]\npub fn f() {}"
        )
        .len(),
        1
    );
    assert!(
        find_lint_silencing_violations(
            "crates/mehh-ai/src/x.rs",
            "#[expect(clippy::expect_used, reason = \"compile-time constant regex\")]\nstatic RE: usize = 0;"
        )
        .is_empty()
    );

    // 9. Alternative SseParser constructors and multi-line calls must be flagged.
    assert_eq!(
        find_sse_driver_violations(
            "crates/mehh-ai/src/custom.rs",
            "pub fn s() { let _ = SseParser::default(); }"
        )
        .len(),
        1
    );
    assert_eq!(
        find_sse_driver_violations(
            "crates/mehh-ai/src/custom.rs",
            "pub fn s() { let _ = SseParser\n    ::with_max_buffer_bytes(1024); }"
        )
        .len(),
        1
    );

    // 10. Per-test env lock bypass in a file that already defines `ENV_MUTEX`, plus imported `set_var`, must be flagged.
    let multi_test_bypass = r#"
static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[test]
fn guarded() {
    let _g = ENV_MUTEX.lock().unwrap();
    std::env::set_var("FOO", "1");
}
#[test]
fn unguarded_second_test() {
    use std::env::set_var;
    set_var("FOO", "2");
}
"#;
    assert_eq!(
        find_test_env_mutation_violations("crates/mehh-ai/src/foo.rs", multi_test_bypass).len(),
        1
    );

    // 11. Commented-out Cargo.toml deny lints must fail `has_workspace_clippy_deny_lints`.
    let commented_cargo = r#"
[workspace.lints.clippy]
# unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
"#;
    assert!(!has_workspace_clippy_deny_lints(
        commented_cargo,
        &["unwrap_used", "expect_used", "panic"]
    ));
}

fn find_blocking_calls_in_async_ui_hot_paths(rel_path: &str, raw_src: &str) -> Vec<String> {
    let is_target = rel_path.starts_with("crates/mehh-coding-agent/src/interactive/events/")
        || rel_path == "crates/mehh-coding-agent/src/interactive/commands/autocomplete.rs";
    if !is_target || is_pure_test_module_path(rel_path) {
        return Vec::new();
    }
    let stripped = strip_non_code_and_cfg_test(raw_src);
    let bytes = stripped.as_bytes();
    let n = bytes.len();
    let mut violations = Vec::new();
    let mut i = 0usize;

    let find_matching_delim = |start: usize, open: u8, close: u8| -> Option<usize> {
        let mut depth = 0usize;
        let mut idx = start;
        while idx < n {
            if bytes[idx] == open {
                depth += 1;
            } else if bytes[idx] == close {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx);
                }
            }
            idx += 1;
        }
        None
    };

    while i < n {
        if let Some(rel_off) = stripped[i..].find("async fn ") {
            let fn_start = i + rel_off;
            // Find the opening `{` of the function body (after parameters and optional `-> ReturnType`)
            let mut cur = fn_start + "async fn ".len();
            let mut paren_depth = 0usize;
            let mut body_open = None;
            while cur < n {
                match bytes[cur] {
                    b'(' => paren_depth += 1,
                    b')' => paren_depth = paren_depth.saturating_sub(1),
                    b'{' if paren_depth == 0 => {
                        body_open = Some(cur);
                        break;
                    }
                    b';' if paren_depth == 0 => break,
                    _ => {}
                }
                cur += 1;
            }
            let Some(open_idx) = body_open else {
                i = fn_start + "async fn ".len();
                continue;
            };
            let Some(close_idx) = find_matching_delim(open_idx, b'{', b'}') else {
                break;
            };
            let mut body_buf = stripped[open_idx..=close_idx].as_bytes().to_vec();
            // Blank out any `spawn_blocking(...)` call bodies inside this async fn.
            let body_str = std::str::from_utf8(&stripped.as_bytes()[open_idx..=close_idx]).unwrap_or("");
            let mut sb_pos = 0usize;
            while let Some(sb_rel) = body_str[sb_pos..].find("spawn_blocking(") {
                let paren_open = sb_pos + sb_rel + "spawn_blocking".len();
                let mut depth = 0usize;
                let mut j = paren_open;
                while j < body_buf.len() {
                    if body_buf[j] == b'(' {
                        depth += 1;
                    } else if body_buf[j] == b')' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            for b in &mut body_buf[paren_open..=j] {
                                if *b != b'\n' {
                                    *b = b' ';
                                }
                            }
                            sb_pos = j + 1;
                            break;
                        }
                    }
                    j += 1;
                }
                if j >= body_buf.len() {
                    break;
                }
            }
            let masked_body = String::from_utf8_lossy(&body_buf);
            let forbidden = [
                "std::fs::read_dir",
                "list_sessions(",
                "ModelRegistry::load_or_default",
                ".finish_prompt(",
                ".apply_tree_navigation(",
            ];
            for (line_off, line) in masked_body.lines().enumerate() {
                for pat in forbidden {
                    if line.contains(pat) {
                        let base_line = stripped[..open_idx].lines().count();
                        violations.push(format!(
                            "{rel_path}:{}: forbidden blocking call `{pat}` inside async fn",
                            base_line + line_off + 1
                        ));
                    }
                }
            }
            i = close_idx + 1;
        } else {
            break;
        }
    }

    violations
}

#[test]
fn async_ui_hot_paths_do_not_call_blocking_apis_outside_spawn_blocking() {
    let root = workspace_root();
    let mut violations = Vec::new();
    for (rel, abs) in collect_crate_production_rs_files(&root) {
        let src = fs::read_to_string(&abs).expect("readable source");
        violations.extend(find_blocking_calls_in_async_ui_hot_paths(&rel, &src));
    }
    assert!(
        violations.is_empty(),
        "Blocking sync calls detected inside async UI hot-paths:\n{}",
        violations.join("\n")
    );

    // Detector self-tests:
    let bad_async = r#"
pub async fn ui_handler(session: &mut Session) {
    let _ = std::fs::read_dir(".");
    let _ = list_sessions(&session.cwd);
    let _ = ModelRegistry::load_or_default(None);
    let _ = session.finish_prompt(&[]);
    let _ = session.apply_tree_navigation("e1", None, None);
}
"#;
    assert_eq!(
        find_blocking_calls_in_async_ui_hot_paths(
            "crates/mehh-coding-agent/src/interactive/events/mod.rs",
            bad_async
        )
        .len(),
        5,
        "all 5 blocking patterns inside async fn must be caught"
    );

    let safe_spawn_blocking = r#"
pub async fn ui_handler(cwd: std::path::PathBuf) {
    let _ = tokio::task::spawn_blocking(move || {
        let _ = std::fs::read_dir(&cwd);
        let _ = list_sessions(&cwd);
        let _ = ModelRegistry::load_or_default(None);
    }).await;
}
pub fn sync_helper(cwd: &std::path::Path) {
    let _ = list_sessions(cwd);
}
#[cfg(test)]
mod tests {
    async fn ok_in_tests() {
        let _ = std::fs::read_dir(".");
    }
}
"#;
    assert!(
        find_blocking_calls_in_async_ui_hot_paths(
            "crates/mehh-coding-agent/src/interactive/events/tasks.rs",
            safe_spawn_blocking
        )
        .is_empty(),
        "spawn_blocking, sync fn, and #[cfg(test)] must be allowed"
    );
}
