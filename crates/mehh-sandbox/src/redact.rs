use crate::prepare::is_secret_env_key;

/// Summary of secret patterns redacted from tool output before reaching the model or disk logs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RedactionSummary {
    pub count: usize,
    pub categories: Vec<&'static str>,
}

impl RedactionSummary {
    fn record(&mut self, category: &'static str) {
        self.count += 1;
        if !self.categories.contains(&category) {
            self.categories.push(category);
        }
    }
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_bearer_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=' | b'~')
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !prev.is_ascii_alphanumeric() && prev != b'_'
}

fn scan_token_end(bytes: &[u8], start: usize, pred: fn(u8) -> bool) -> usize {
    let mut i = start;
    while i < bytes.len() && pred(bytes[i]) {
        i += 1;
    }
    i
}

fn has_mixed_secret_entropy(s: &str) -> bool {
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    let has_upper = s.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = s.bytes().any(|b| b.is_ascii_lowercase());
    (has_digit && (has_upper || has_lower)) || (has_upper && has_lower)
}

fn try_match_pem_block(input: &str, pos: usize) -> Option<usize> {
    let slice = &input[pos..];
    if !slice.starts_with("-----BEGIN ") {
        return None;
    }
    let header_line_end = slice.find('\n').unwrap_or(slice.len());
    let header_line = slice[..header_line_end].trim_end_matches('\r');
    if !header_line.ends_with("PRIVATE KEY-----") {
        return None;
    }
    let after_header = header_line.len();
    if let Some(end_rel) = slice[after_header..].find("-----END ") {
        let tail = &slice[after_header + end_rel..];
        let tail_line_end = tail.find('\n').unwrap_or(tail.len());
        let tail_line = &tail[..tail_line_end];
        if let Some(close_rel) = tail_line[9..].find("-----") {
            let end_offset = pos + after_header + end_rel + 9 + close_rel + 5;
            if input.is_char_boundary(end_offset) {
                return Some(end_offset);
            }
        }
    }
    let single_line_end = pos + header_line_end;
    input.is_char_boundary(single_line_end).then_some(single_line_end)
}

fn try_match_prefixed_key(input: &str, pos: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    if !is_word_boundary_before(bytes, pos) {
        return None;
    }
    let slice = &input[pos..];

    const STRONG_PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 16),
        ("sk-proj-", 16),
        ("github_pat_", 20),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghu_", 20),
        ("ghs_", 20),
        ("ghr_", 20),
        ("xoxb-", 15),
        ("xoxp-", 15),
        ("xoxs-", 15),
        ("xoxa-", 15),
        ("AIza", 28),
        ("hf_", 20),
        ("gsk_", 20),
    ];

    for &(prefix, min_suffix) in STRONG_PREFIXES {
        if slice.starts_with(prefix) {
            let end = scan_token_end(bytes, pos + prefix.len(), is_token_char);
            if end - (pos + prefix.len()) >= min_suffix && input.is_char_boundary(end) {
                return Some(end);
            }
        }
    }

    if slice.starts_with("AKIA") {
        let end = scan_token_end(bytes, pos + 4, |b| b.is_ascii_uppercase() || b.is_ascii_digit());
        if end - (pos + 4) == 16 && input.is_char_boundary(end) {
            return Some(end);
        }
    }

    if slice.starts_with("sk-") && !slice.starts_with("sk-ant-") && !slice.starts_with("sk-proj-") {
        let end = scan_token_end(bytes, pos + 3, is_token_char);
        if input.is_char_boundary(end) {
            let tail = &input[pos + 3..end];
            if tail.len() >= 24 && has_mixed_secret_entropy(tail) {
                return Some(end);
            }
        }
    }

    None
}

fn try_match_bearer(input: &str, pos: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    if !is_word_boundary_before(bytes, pos) {
        return None;
    }
    let slice = &input[pos..];
    if slice.len() < 7 || !slice.as_bytes()[..7].eq_ignore_ascii_case(b"bearer ") {
        return None;
    }
    let mut tok_start = pos + 7;
    while tok_start < bytes.len() && bytes[tok_start] == b' ' {
        tok_start += 1;
    }
    if input[tok_start..].starts_with("[REDACTED") {
        return None;
    }
    let end = scan_token_end(bytes, tok_start, is_bearer_token_char);
    if !input.is_char_boundary(end) {
        return None;
    }
    let token = &input[tok_start..end];
    if token.len() >= 20 && has_mixed_secret_entropy(token) {
        Some((tok_start, end))
    } else {
        None
    }
}

fn is_placeholder_secret_value(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.is_empty()
        || trimmed.starts_with("[REDACTED")
        || trimmed.starts_with('$')
        || (trimmed.starts_with('<') && trimmed.ends_with('>'))
        || trimmed.chars().all(|c| c == '*')
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("false")
}

fn try_match_secret_env_line(line: &str) -> Option<(usize, usize)> {
    // Handles leading whitespace, `export ` / `set ` prefixes, and `KEY=VALUE` lines inside env dumps.
    let ws = line.len() - line.trim_start().len();
    let after_ws = &line[ws..];
    let prefix_len = if after_ws.starts_with("export ") {
        7
    } else if after_ws
        .as_bytes()
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"set "))
    {
        4
    } else {
        0
    };
    let rest = &after_ws[prefix_len..];
    let rest_ws = rest.len() - rest.trim_start().len();
    let ident_slice = &rest[rest_ws..];
    let eq_rel = ident_slice.find('=')?;
    let key = ident_slice[..eq_rel].trim();
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || !is_secret_env_key(key)
    {
        return None;
    }
    let val_start = ws + prefix_len + rest_ws + eq_rel + 1;
    let raw_val = &line[val_start..];
    let unquoted = raw_val
        .trim()
        .trim_matches('"')
        .trim_matches('\'');
    if unquoted.len() < 8 || is_placeholder_secret_value(unquoted) {
        return None;
    }
    Some((val_start, line.len()))
}

fn try_match_inline_env_secret(line: &str, pos: usize) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    if !is_word_boundary_before(bytes, pos) {
        return None;
    }
    let mut k_end = pos;
    while k_end < bytes.len() && (bytes[k_end].is_ascii_alphanumeric() || bytes[k_end] == b'_') {
        k_end += 1;
    }
    if k_end == pos || k_end >= bytes.len() || bytes[k_end] != b'=' {
        return None;
    }
    let key = &line[pos..k_end];
    if !is_secret_env_key(key) {
        return None;
    }
    let val_start = k_end + 1;
    if val_start >= bytes.len() {
        return None;
    }
    let val_end = match bytes[val_start] {
        q @ (b'"' | b'\'') => {
            let mut i = val_start + 1;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            if i < bytes.len() {
                i + 1
            } else {
                bytes.len()
            }
        }
        _ => {
            let mut i = val_start;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            i
        }
    };
    if !line.is_char_boundary(val_start) || !line.is_char_boundary(val_end) {
        return None;
    }
    let unquoted = line[val_start..val_end].trim_matches('"').trim_matches('\'');
    if unquoted.len() < 8 || is_placeholder_secret_value(unquoted) {
        return None;
    }
    Some((val_start, val_end))
}

fn redact_line_inline(line: &str, summary: &mut RedactionSummary) -> String {
    let mut out = String::with_capacity(line.len());
    let mut pos = 0usize;

    while pos < line.len() {
        if let Some(end) = try_match_prefixed_key(line, pos) {
            out.push_str("[REDACTED:api_key]");
            summary.record("api_key");
            pos = end;
            continue;
        }
        if let Some((tok_start, end)) = try_match_bearer(line, pos) {
            out.push_str(&line[pos..tok_start]);
            out.push_str("[REDACTED:bearer_token]");
            summary.record("bearer_token");
            pos = end;
            continue;
        }
        if let Some((val_start, val_end)) = try_match_inline_env_secret(line, pos) {
            out.push_str(&line[pos..val_start]);
            out.push_str("[REDACTED:env_secret]");
            summary.record("env_secret");
            pos = val_end;
            continue;
        }
        let ch = line[pos..].chars().next().unwrap_or('\0');
        out.push(ch);
        pos += ch.len_utf8();
    }

    out
}

/// Redacts private keys, API tokens, Bearer tokens, and secret environment dumps from output text.
pub fn redact_secrets(input: &str) -> (String, RedactionSummary) {
    let mut summary = RedactionSummary::default();
    if input.is_empty() {
        return (String::new(), summary);
    }

    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while pos < input.len() {
        if input[pos..].starts_with("-----BEGIN ") {
            if let Some(end) = try_match_pem_block(input, pos) {
                out.push_str("[REDACTED:private_key]");
                summary.record("private_key");
                pos = end;
                continue;
            }
        }

        let line_end = match input[pos..].find('\n') {
            Some(rel) => pos + rel,
            None => input.len(),
        };
        let has_nl = line_end < input.len();
        let line = &input[pos..line_end];

        if let Some((val_start, val_end)) = try_match_secret_env_line(line) {
            out.push_str(&line[..val_start]);
            out.push_str("[REDACTED:env_secret]");
            let _ = val_end;
            summary.record("env_secret");
        } else {
            let redacted_line = redact_line_inline(line, &mut summary);
            out.push_str(&redacted_line);
        }

        if has_nl {
            out.push('\n');
            pos = line_end + 1;
        } else {
            pos = line_end;
        }
    }

    (out, summary)
}
