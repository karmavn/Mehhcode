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
];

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

fn parse_internal_deps(cargo_toml: &str) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    let mut in_prod_deps = false;

    for raw_line in cargo_toml.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            in_prod_deps = line == "[dependencies]"
                || (line.starts_with("[target.") && line.ends_with(".dependencies]"));
            if let Some(rest) = line.strip_prefix("[dependencies.") {
                if let Some(name) = rest.strip_suffix(']') {
                    let name = name.trim().trim_matches('"').trim_matches('\'');
                    if name.starts_with("mehh-") {
                        deps.insert(name.to_string());
                    }
                }
            } else if line.starts_with("[target.") {
                if let Some((_, rest)) = line.split_once(".dependencies.") {
                    if let Some(name) = rest.strip_suffix(']') {
                        let name = name.trim().trim_matches('"').trim_matches('\'');
                        if name.starts_with("mehh-") {
                            deps.insert(name.to_string());
                        }
                    }
                }
            }
            continue;
        }

        if !in_prod_deps {
            continue;
        }

        if let Some((lhs, _)) = line.split_once('=') {
            let key = lhs.split('.').next().unwrap_or("").trim();
            let key = key.trim_matches('"').trim_matches('\'');
            if key.starts_with("mehh-") {
                deps.insert(key.to_string());
            }
        }
    }

    deps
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
            || matches!(
                cleaned,
                "Cargo.toml" | "clippy.toml" | "deny.toml" | "AGENTS.md" | "FEATURE_MAP.md"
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
    // Layer 1: core agent loop
    map.insert("mehh-agent", BTreeSet::from(["mehh-ai"]));
    // Layer 2: capabilities (no cross-dependencies, no mehh-tui or mehh-coding-agent)
    map.insert("mehh-codemode", BTreeSet::from(["mehh-agent", "mehh-ai"]));
    map.insert(
        "mehh-mcp",
        BTreeSet::from(["mehh-agent", "mehh-ai", "mehh-sandbox"]),
    );
    map.insert(
        "mehh-tools",
        BTreeSet::from(["mehh-agent", "mehh-ai", "mehh-sandbox"]),
    );
    // Layer 3: session/TUI/RPC orchestration
    map.insert(
        "mehh-coding-agent",
        BTreeSet::from([
            "mehh-agent",
            "mehh-ai",
            "mehh-codemode",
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

const ALLOWED_HTTP_CLIENT_CONSTRUCTOR_FILES: &[&str] = &[
    "crates/mehh-ai/src/http_safety.rs",
    "crates/mehh-ai/src/oauth.rs",
    "crates/mehh-ai/src/retry.rs",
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

fn parse_outer_attr_end(buf: &[u8], start: usize) -> Option<(usize, String)> {
    let n = buf.len();
    if start >= n || buf[start] != b'#' {
        return None;
    }
    let mut i = start + 1;
    while i < n && buf[i].is_ascii_whitespace() {
        i += 1;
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
    Some((i, compact))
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

    // Bucket 3: struct fields, enum variants, and expression statements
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
    norm_path.ends_with("/tests.rs") || norm_path.contains("/tests/")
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
    let mut violations = Vec::new();

    if ALLOWED_HTTP_CLIENT_CONSTRUCTOR_FILES.contains(&norm_path.as_str()) {
        if !prod_src.contains("redirect::Policy::none") || !prod_src.contains("SafeDnsResolver") {
            violations.push(format!(
                "{norm_path}: centralized HTTP client builder must enforce both `redirect::Policy::none()` and `SafeDnsResolver`"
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
        }
        return violations;
    }

    for (idx, line) in prod_src.lines().enumerate() {
        for qualified in [
            "reqwest::Client::new",
            "reqwest::Client::builder",
            "reqwest::Client::default",
            "reqwest::ClientBuilder",
            "reqwest::get",
        ] {
            if contains_token_bounded(line, qualified, false) {
                violations.push(format!(
                    "{norm_path}:{} disallowed `{qualified}` outside centralized HTTP safety constructors (use `mehh_ai::http_safety::build_safe_http_client` or `default_http_client`)",
                    idx + 1
                ));
            }
        }
        for unqualified in [
            "Client::new",
            "Client::builder",
            "Client::default",
            "ClientBuilder::new",
            "ClientBuilder::default",
        ] {
            if contains_token_bounded(line, unqualified, true) {
                violations.push(format!(
                    "{norm_path}:{} disallowed `{unqualified}` outside centralized HTTP safety constructors (use `mehh_ai::http_safety::build_safe_http_client` or `default_http_client`)",
                    idx + 1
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

fn collect_crate_production_rs_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut rs_files = Vec::new();
    let crates_dir = root.join("crates");
    for entry in fs::read_dir(&crates_dir).expect("crates/ directory must exist") {
        let entry = entry.expect("crate dir entry must be readable");
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_files_with_extensions(&src_dir, &["rs"], &mut rs_files);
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
}

#[test]
fn all_workspace_crates_enable_guardrail_lints() {
    let root = workspace_root();
    let crates_dir = root.join("crates");

    for entry in fs::read_dir(&crates_dir).expect("crates/ directory must exist") {
        let entry = entry.expect("crate dir entry must be readable");
        let path = entry.path();
        if !path.is_dir() {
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
    for rel in ["Cargo.toml", "clippy.toml", "deny.toml", "AGENTS.md", "FEATURE_MAP.md"] {
        let p = root.join(rel);
        if p.exists() {
            files.push(p);
        }
    }
    let workflows = root.join(".github").join("workflows");
    if workflows.is_dir() {
        collect_files_with_extensions(&workflows, &["yml", "yaml"], &mut files);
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
fn agents_md_has_no_stale_typescript_workspace_references() {
    let root = workspace_root();
    let agents_md = fs::read_to_string(root.join("AGENTS.md"))
        .expect("AGENTS.md must exist at workspace root");
    let stale = find_stale_agents_tokens(&agents_md);
    assert!(
        stale.is_empty(),
        "AGENTS.md still contains stale TypeScript workspace references: {stale:?}"
    );
}

fn assert_workflow_enforces_guard(workflow_rel_path: &str, workflow_yml: &str, require_deny: bool) {
    let required = [
        "--workspace",
        "--no-deps",
        "--lib",
        "--bins",
        "clippy::unwrap_used",
        "clippy::panic",
    ];
    for req in required {
        assert!(
            workflow_yml.contains(req),
            "{workflow_rel_path} must enforce '{req}'"
        );
    }
    if require_deny {
        assert!(
            workflow_yml
                .lines()
                .any(|l| !l.trim_start().starts_with('#') && l.contains("cargo-deny-action")),
            "{workflow_rel_path} must enforce active 'cargo-deny-action' step"
        );
    }
    let guard_line = workflow_yml
        .lines()
        .find(|l| {
            !l.trim_start().starts_with('#')
                && l.contains("clippy::unwrap_used")
                && l.contains("clippy::panic")
        })
        .unwrap_or_else(|| panic!("{workflow_rel_path}: workspace unwrap/panic guard line must exist"));
    assert!(
        guard_line.contains("run:")
            && guard_line.contains("--workspace")
            && guard_line.contains("--no-deps")
            && guard_line.contains("--lib")
            && guard_line.contains("--bins")
            && guard_line.contains("-D clippy::unwrap_used")
            && guard_line.contains("-D clippy::panic"),
        "{workflow_rel_path} workspace unwrap/panic guard must be a single-line step denying unwrap_used/panic with --workspace --no-deps --lib --bins: {guard_line}"
    );
}

#[test]
fn ci_enforces_production_unwrap_and_panic_guard() {
    let root = workspace_root();
    let ci_yml = fs::read_to_string(root.join(".github").join("workflows").join("ci.yml"))
        .expect(".github/workflows/ci.yml must exist");
    assert_workflow_enforces_guard(".github/workflows/ci.yml", &ci_yml, true);
    let macos_yml = fs::read_to_string(root.join(".github").join("workflows").join("macos.yml"))
        .expect(".github/workflows/macos.yml must exist");
    assert_workflow_enforces_guard(".github/workflows/macos.yml", &macos_yml, false);
}

#[test]
fn feature_map_exists_and_all_referenced_paths_exist() {
    let root = workspace_root();
    let map_path = root.join("FEATURE_MAP.md");
    let content = fs::read_to_string(&map_path)
        .expect("FEATURE_MAP.md must exist at workspace root");
    let refs = extract_repo_paths_from_markdown(&content);
    assert!(
        refs.len() >= 15,
        "FEATURE_MAP.md should reference at least 15 real workspace paths, found {}",
        refs.len()
    );
    let missing: Vec<_> = refs
        .into_iter()
        .filter(|rel| !root.join(rel).exists())
        .collect();
    assert!(
        missing.is_empty(),
        "FEATURE_MAP.md references non-existent paths: {missing:?}"
    );
}

#[test]
fn production_http_clients_are_centralized_and_hardened() {
    let root = workspace_root();
    for allowed in ALLOWED_HTTP_CLIENT_CONSTRUCTOR_FILES {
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
fn helper_extracts_feature_map_paths() {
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
