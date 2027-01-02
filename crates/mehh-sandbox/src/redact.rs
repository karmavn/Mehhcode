use crate::policy::{NetworkMode, SandboxConfig, SandboxPolicy};
use crate::prepare::{is_non_secret_aws_config_key, is_secret_env_key};

/// Returns true if `key` is an ambient HTTP/SOCKS proxy environment variable name.
pub fn is_proxy_env_key(key: &str) -> bool {
    matches!(
        key.to_ascii_uppercase().as_str(),
        "HTTP_PROXY"
            | "HTTPS_PROXY"
            | "ALL_PROXY"
            | "NO_PROXY"
            | "FTP_PROXY"
            | "CGI_HTTP_PROXY"
    )
}

/// Returns true if `key` can hijack a sandbox wrapper process (dynamic linker,
/// glibc locale/resolver paths, or shell startup files).
pub fn is_dangerous_wrapper_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || matches!(
            upper.as_str(),
            "GCONV_PATH"
                | "IFS"
                | "BASH_ENV"
                | "ENV"
                | "ZDOTDIR"
                | "HOSTALIASES"
                | "LOCPATH"
                | "NLSPATH"
                | "RES_OPTIONS"
                | "LOCALDOMAIN"
                | "GETCONF_DIR"
        )
}

/// Returns true when inherited host proxy environment variables should be stripped
/// from a child process (any policy other than `DangerFullAccess` when network is not `Full`).
pub fn should_strip_inherited_proxy_env(cfg: &SandboxConfig) -> bool {
    cfg.policy != SandboxPolicy::DangerFullAccess && cfg.network != NetworkMode::Full
}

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

fn is_basic_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')
}

fn has_auth_header_prefix_before(bytes: &[u8], pos: usize) -> bool {
    let mut i = pos;
    while i > 0 && matches!(bytes[i - 1], b' ' | b'\t' | b'"' | b'\'') {
        i -= 1;
    }
    if i == 0 || bytes[i - 1] != b':' {
        return false;
    }
    i -= 1;
    while i > 0 && matches!(bytes[i - 1], b' ' | b'\t' | b'"' | b'\'') {
        i -= 1;
    }
    let hdr_end = i;
    while i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'-' | b'_')) {
        i -= 1;
    }
    let hdr = &bytes[i..hdr_end];
    hdr.eq_ignore_ascii_case(b"authorization") || hdr.eq_ignore_ascii_case(b"proxy-authorization")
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

fn is_redactable_env_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && key.bytes().any(|b| b.is_ascii_uppercase())
        && !is_non_secret_aws_config_key(key)
        && is_secret_env_key(key)
}

fn normalize_structured_key_to_upper_snake(key: &str) -> Option<String> {
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    let mut out = String::with_capacity(key.len() + 4);
    let mut prev_lower_or_digit = false;
    for b in key.bytes() {
        if b == b'-' || b == b'_' {
            if !out.ends_with('_') {
                out.push('_');
            }
            prev_lower_or_digit = false;
        } else if b.is_ascii_uppercase() {
            if prev_lower_or_digit && !out.ends_with('_') {
                out.push('_');
            }
            out.push(b as char);
            prev_lower_or_digit = false;
        } else {
            out.push(b.to_ascii_uppercase() as char);
            prev_lower_or_digit = b.is_ascii_lowercase() || b.is_ascii_digit();
        }
    }
    (!out.is_empty()).then_some(out)
}

fn is_redactable_structured_key(key: &str) -> bool {
    normalize_structured_key_to_upper_snake(key)
        .is_some_and(|norm| !is_non_secret_aws_config_key(&norm) && is_secret_env_key(&norm))
}

fn is_pem_meta_line(trimmed: &str) -> bool {
    trimmed.starts_with("Proc-Type:") || trimmed.starts_with("DEK-Info:")
}

fn is_pem_base64_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

fn strip_varying_log_prefix<'a>(line: &'a str, expected_prefix: &str) -> Option<&'a str> {
    if let Some(rest) = line.strip_prefix(expected_prefix) {
        return Some(rest);
    }
    if expected_prefix.is_empty() {
        return None;
    }
    for meta in ["Proc-Type:", "DEK-Info:"] {
        if let Some(idx) = line.find(meta) {
            return Some(&line[idx..]);
        }
    }
    for sep in [": ", "| "] {
        for (idx, _) in line.rmatch_indices(sep) {
            let cand = line[idx + sep.len()..].trim();
            if is_pem_base64_line(cand) || is_pem_meta_line(cand) {
                return Some(cand);
            }
        }
    }
    let trimmed = line.trim_start();
    if let Some((_, tail)) = trimmed.rsplit_once(' ') {
        let cand = tail.trim();
        if is_pem_base64_line(cand) || is_pem_meta_line(cand) {
            return Some(cand);
        }
    }
    None
}

fn next_non_blank_line_has_end_marker(input: &str, mut cursor: usize, end_marker: &str) -> bool {
    while cursor < input.len() {
        let nl = input[cursor..].find('\n').map_or(input.len(), |r| cursor + r);
        let line = input[cursor..nl].trim_end_matches('\r');
        if !line.trim().is_empty() {
            return line.contains(end_marker);
        }
        if nl >= input.len() {
            break;
        }
        cursor = nl + 1;
    }
    false
}

fn try_match_json_escaped_pem(
    slice: &str,
    pos: usize,
    end_marker: &str,
    last_escaped_nl_rel: Option<usize>,
) -> Option<usize> {
    let last_esc = last_escaped_nl_rel?;
    let header_end = slice.find("-----").and_then(|i| {
        let after = &slice[i + 5..];
        after.find("-----").map(|j| i + 5 + j + 5)
    })?;
    if last_esc < header_end {
        return None;
    }
    let line_end = slice.find(['\n', '\r']).unwrap_or(slice.len());
    let same_line = &slice[..line_end];
    if !same_line[header_end..].contains("\\n") && !same_line[header_end..].contains("\\r") {
        return None;
    }
    if let Some(end_rel) = same_line[header_end..].find(end_marker) {
        let end_offset = pos + header_end + end_rel + end_marker.len();
        return Some(end_offset);
    }
    // Truncated JSON-escaped PEM before `-----END ...`: stop at unescaped `"` or end of line.
    let bytes = same_line.as_bytes();
    let mut i = header_end;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            break;
        }
        i += 1;
    }
    Some(pos + i)
}

fn try_match_pem_block(
    input: &str,
    pos: usize,
    line_prefix: &str,
    last_escaped_nl_rel: Option<usize>,
) -> Option<usize> {
    let slice = &input[pos..];
    let after_begin = slice.strip_prefix("-----BEGIN ")?;
    let header_line_end = slice.find('\n').unwrap_or(slice.len());
    let header_line = slice[..header_line_end].trim_end_matches('\r');
    let after_begin_line = &after_begin[..header_line_end.saturating_sub(11).min(after_begin.len())];
    let (label, rest_on_line) = after_begin_line.split_once("-----")?;
    if !label.ends_with("PRIVATE KEY") && !label.ends_with("PRIVATE KEY BLOCK") {
        return None;
    }
    let end_marker = format!("-----END {label}-----");
    let header_after_len = 11 + label.len() + 5;
    if let Some(inline_rel) = rest_on_line.find(&end_marker) {
        let end_offset = pos + header_after_len + inline_rel + end_marker.len();
        return input.is_char_boundary(end_offset).then_some(end_offset);
    }
    if let Some(escaped_end) =
        try_match_json_escaped_pem(slice, pos, &end_marker, last_escaped_nl_rel)
    {
        return input.is_char_boundary(escaped_end).then_some(escaped_end);
    }
    if !rest_on_line.trim().is_empty() {
        return None;
    }

    let mut scan_end = pos + header_line.len();
    let mut cur = pos + header_line_end;
    if cur < input.len() && input.as_bytes()[cur] == b'\n' {
        cur += 1;
    } else {
        return input.is_char_boundary(scan_end).then_some(scan_end);
    }

    let mut in_body = false;
    let mut saw_meta = false;
    let mut saw_header_blank = false;
    while cur < input.len() {
        let next_nl = input[cur..].find('\n').map_or(input.len(), |r| cur + r);
        let line = input[cur..next_nl].trim_end_matches('\r');
        if let Some(rel) = line.find(&end_marker) {
            let before = &line[..rel];
            let after = &line[rel + end_marker.len()..];
            if (after.trim().is_empty()
                || after.bytes().next().is_some_and(|b| {
                    matches!(
                        b,
                        b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'\\' | b' ' | b'\t'
                    )
                }))
                && (before.trim().is_empty()
                    || (!line_prefix.is_empty()
                        && (before.starts_with(line_prefix)
                            || before.ends_with(' ')
                            || before.ends_with('\t')
                            || before.ends_with(':'))))
            {
                scan_end = cur + rel + end_marker.len();
                break;
            }
        }
        let (allow_short_b64, allow_meta_blank, unprefixed) = if line_prefix.is_empty() {
            (true, true, line)
        } else if let Some(rest) = line.strip_prefix(line_prefix) {
            (true, true, rest)
        } else if is_pem_base64_line(line.trim()) || is_pem_meta_line(line.trim()) {
            (true, false, line)
        } else if let Some(rest) = strip_varying_log_prefix(line, line_prefix) {
            (false, false, rest)
        } else {
            (false, false, line)
        };
        let trimmed = unprefixed.trim();
        if !in_body && !saw_header_blank && is_pem_meta_line(trimmed) {
            saw_meta = true;
            scan_end = next_nl;
        } else if !in_body && saw_meta && !saw_header_blank && trimmed.is_empty() && allow_meta_blank {
            // Encrypted PEM headers allow one blank separator line before base64 body,
            // committed only if base64 lines actually follow.
            saw_header_blank = true;
        } else if in_body
            && trimmed.is_empty()
            && next_nl < input.len()
            && next_non_blank_line_has_end_marker(input, next_nl + 1, &end_marker)
        {
            // Keep scanning so a short-line lookahead past blank lines also swallows END.
        } else if is_pem_base64_line(trimmed)
            && (allow_short_b64
                || ((trimmed.len() >= 16 || trimmed.ends_with('='))
                    && has_mixed_secret_entropy(trimmed))
                || (in_body
                    && next_nl < input.len()
                    && next_non_blank_line_has_end_marker(input, next_nl + 1, &end_marker)))
        {
            in_body = true;
            scan_end = next_nl;
        } else {
            break;
        }
        if next_nl >= input.len() {
            break;
        }
        cur = next_nl + 1;
    }
    input.is_char_boundary(scan_end).then_some(scan_end)
}

const STRONG_PREFIXES: &[(&str, usize)] = &[
    ("sk-ant-", 16),
    ("sk-proj-", 16),
    ("sk_live_", 16),
    ("rk_live_", 16),
    ("whsec_", 16),
    ("github_pat_", 20),
    ("ghp_", 20),
    ("gho_", 20),
    ("ghu_", 20),
    ("ghs_", 20),
    ("ghr_", 20),
    ("glpat-", 16),
    ("gloas-", 16),
    ("glrt-", 16),
    ("npm_", 24),
    ("pypi-", 32),
    ("dop_v1_", 32),
    ("doo_v1_", 32),
    ("xoxb-", 15),
    ("xoxp-", 15),
    ("xoxs-", 15),
    ("xoxa-", 15),
    ("AIza", 28),
    ("hf_", 20),
    ("gsk_", 20),
    ("xai-", 8),
    ("fw_", 12),
    ("csk-", 12),
    ("pplx-", 12),
];

const FAST_PREFIX_BYTES: [bool; 128] = {
    let mut table = [false; 128];
    let mut i = 0;
    while i < STRONG_PREFIXES.len() {
        let b = STRONG_PREFIXES[i].0.as_bytes()[0];
        if (b as usize) < 128 {
            table[b as usize] = true;
        }
        i += 1;
    }
    // Additional non-STRONG_PREFIXES starters: AKIA/ASIA/ABSK, bedrock-api-key-, sk-, ya29., SG., eyJ
    table[b'A' as usize] = true;
    table[b'b' as usize] = true;
    table[b's' as usize] = true;
    table[b'y' as usize] = true;
    table[b'S' as usize] = true;
    table[b'e' as usize] = true;
    table
};

fn is_url_scheme_start_byte(b: u8) -> bool {
    matches!(b, b'h' | b'H' | b'p' | b'P' | b'm' | b'M' | b'r' | b'R' | b'a' | b'A' | b'f' | b'F' | b's' | b'S')
}

fn try_match_prefixed_key(input: &str, pos: usize) -> Option<(usize, &'static str, &'static str)> {
    let bytes = input.as_bytes();
    if !is_word_boundary_before(bytes, pos) {
        return None;
    }
    let slice = &input[pos..];

    for &(prefix, min_suffix) in STRONG_PREFIXES {
        if slice.starts_with(prefix) {
            let end = scan_token_end(bytes, pos + prefix.len(), is_token_char);
            if end - (pos + prefix.len()) >= min_suffix && input.is_char_boundary(end) {
                return Some((end, "[REDACTED:api_key]", "api_key"));
            }
        }
    }

    for &(prefix, min_suffix) in &[("ABSK", 16), ("bedrock-api-key-", 12)] {
        if slice.starts_with(prefix) {
            let end = scan_token_end(bytes, pos + prefix.len(), |b| {
                is_token_char(b) || matches!(b, b'+' | b'/' | b'=')
            });
            if end - (pos + prefix.len()) >= min_suffix && input.is_char_boundary(end) {
                return Some((end, "[REDACTED:api_key]", "api_key"));
            }
        }
    }

    if slice.starts_with("AKIA") || slice.starts_with("ASIA") {
        let end = scan_token_end(bytes, pos + 4, |b| b.is_ascii_uppercase() || b.is_ascii_digit());
        let trailing_boundary =
            end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if end - (pos + 4) == 16 && trailing_boundary && input.is_char_boundary(end) {
            return Some((end, "[REDACTED:api_key]", "api_key"));
        }
    }

    if slice.starts_with("ya29.") {
        let end = scan_token_end(bytes, pos + 5, |b| is_token_char(b) || b == b'.');
        if end - (pos + 5) >= 20 && input.is_char_boundary(end) {
            return Some((end, "[REDACTED:api_key]", "api_key"));
        }
    }

    if slice.starts_with("SG.") {
        let first_end = scan_token_end(bytes, pos + 3, is_token_char);
        if first_end - (pos + 3) >= 16 && first_end < bytes.len() && bytes[first_end] == b'.' {
            let second_end = scan_token_end(bytes, first_end + 1, is_token_char);
            if second_end - (first_end + 1) >= 16 && input.is_char_boundary(second_end) {
                return Some((second_end, "[REDACTED:api_key]", "api_key"));
            }
        }
    }

    if slice.starts_with("eyJ") {
        let is_b64url = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
        let seg1_end = scan_token_end(bytes, pos, is_b64url);
        if seg1_end - pos >= 11 && seg1_end + 4 < bytes.len() && bytes[seg1_end] == b'.' {
            let seg2_start = seg1_end + 1;
            if input[seg2_start..].starts_with("eyJ") {
                let seg2_end = scan_token_end(bytes, seg2_start, is_b64url);
                if seg2_end - seg2_start >= 11 && seg2_end < bytes.len() && bytes[seg2_end] == b'.' {
                    let seg3_start = seg2_end + 1;
                    let seg3_end = scan_token_end(bytes, seg3_start, is_b64url);
                    if seg3_end - seg3_start >= 8 && input.is_char_boundary(seg3_end) {
                        return Some((seg3_end, "[REDACTED:jwt]", "jwt"));
                    }
                }
            }
        }
    }

    if slice.starts_with("sk-") && !slice.starts_with("sk-ant-") && !slice.starts_with("sk-proj-") {
        let end = scan_token_end(bytes, pos + 3, is_token_char);
        if input.is_char_boundary(end) {
            let tail = &input[pos + 3..end];
            if tail.len() >= 24 && has_mixed_secret_entropy(tail) {
                return Some((end, "[REDACTED:api_key]", "api_key"));
            }
        }
    }

    None
}

fn try_match_url_password(line: &str, pos: usize) -> Option<(usize, usize)> {
    const SCHEMES: &[&str] = &[
        "http://",
        "https://",
        "postgres://",
        "postgresql://",
        "mysql://",
        "redis://",
        "rediss://",
        "mongodb://",
        "mongodb+srv://",
        "amqp://",
        "amqps://",
        "ftp://",
        "sftp://",
    ];
    let bytes = line.as_bytes();
    if !is_word_boundary_before(bytes, pos) {
        return None;
    }
    let slice = &line[pos..];
    let scheme_len = SCHEMES
        .iter()
        .find(|s| slice.len() >= s.len() && slice.as_bytes()[..s.len()].eq_ignore_ascii_case(s.as_bytes()))?
        .len();
    let auth_start = pos + scheme_len;
    let mut i = auth_start;
    let mut colon_pos = None;
    let mut at_pos = None;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || matches!(b, b'/' | b'?' | b'#' | b'"' | b'\'' | b'<' | b'>' | b')' | b',' | b';') {
            break;
        }
        if b == b':' && colon_pos.is_none() {
            colon_pos = Some(i);
        } else if b == b'@' {
            at_pos = Some(i);
            break;
        }
        i += 1;
    }
    let (Some(colon), Some(at)) = (colon_pos, at_pos) else {
        return None;
    };
    if colon <= auth_start || at <= colon + 1 {
        return None;
    }
    let pass_start = colon + 1;
    let pass_end = at;
    if !line.is_char_boundary(pass_start) || !line.is_char_boundary(pass_end) {
        return None;
    }
    let pass = &line[pass_start..pass_end];
    if is_placeholder_secret_value(pass) {
        return None;
    }
    Some((pass_start, pass_end))
}

fn try_match_structured_kv_secret(line: &str, pos: usize) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    let quote = match bytes[pos] {
        b'"' => Some(b'"'),
        b'\'' => Some(b'\''),
        _ => None,
    };
    let (key_start, key_end, after_key) = if let Some(q) = quote {
        let ks = pos + 1;
        let mut i = ks;
        while i < bytes.len() && bytes[i] != q && bytes[i] != b'\r' && bytes[i] != b'\n' {
            i += 1;
        }
        if i == ks || i >= bytes.len() || bytes[i] != q {
            return None;
        }
        (ks, i, i + 1)
    } else {
        if !is_word_boundary_before(bytes, pos) {
            return None;
        }
        let mut i = pos;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-')) {
            i += 1;
        }
        if i == pos {
            return None;
        }
        (pos, i, i)
    };
    let key = &line[key_start..key_end];
    if !is_redactable_structured_key(key) {
        return None;
    }
    let mut cur = after_key;
    while cur < bytes.len() && matches!(bytes[cur], b' ' | b'\t') {
        cur += 1;
    }
    if cur >= bytes.len() || bytes[cur] != b':' {
        return None;
    }
    cur += 1;
    while cur < bytes.len() && matches!(bytes[cur], b' ' | b'\t') {
        cur += 1;
    }
    if cur >= bytes.len() {
        return None;
    }
    let val_end = scan_env_value_end(bytes, cur)?;
    if !line.is_char_boundary(cur) || !line.is_char_boundary(val_end) {
        return None;
    }
    let raw_val = &line[cur..val_end];
    let is_quoted = (raw_val.starts_with('"') && raw_val.ends_with('"'))
        || (raw_val.starts_with('\'') && raw_val.ends_with('\''));
    let unquoted = raw_val.trim_matches('"').trim_matches('\'');
    if unquoted.len() < 8 || is_placeholder_secret_value(unquoted) {
        return None;
    }
    if !is_quoted && !has_mixed_secret_entropy(unquoted) && unquoted.len() < 12 {
        return None;
    }
    Some((cur, val_end))
}

fn try_match_auth_scheme(
    input: &str,
    pos: usize,
) -> Option<(usize, usize, &'static str, &'static str)> {
    let bytes = input.as_bytes();
    if !is_word_boundary_before(bytes, pos) {
        return None;
    }
    let slice = &input[pos..];
    let (prefix_len, is_basic) =
        if slice.len() >= 7 && slice.as_bytes()[..7].eq_ignore_ascii_case(b"bearer ") {
            (7, false)
        } else if slice.len() >= 6 && slice.as_bytes()[..6].eq_ignore_ascii_case(b"basic ") {
            (6, true)
        } else {
            return None;
        };
    let mut tok_start = pos + prefix_len;
    while tok_start < bytes.len() && bytes[tok_start] == b' ' {
        tok_start += 1;
    }
    if !is_basic && input[tok_start..].starts_with("[REDACTED") {
        return None;
    }
    if is_basic && !has_auth_header_prefix_before(bytes, pos) {
        return None;
    }
    let pred: fn(u8) -> bool = if is_basic {
        is_basic_token_char
    } else {
        is_bearer_token_char
    };
    let end = scan_token_end(bytes, tok_start, pred);
    if !input.is_char_boundary(end) {
        return None;
    }
    let token = &input[tok_start..end];
    if is_basic {
        if token.len() >= 8 && (has_mixed_secret_entropy(token) || token.ends_with('=')) {
            Some((tok_start, end, "[REDACTED:basic_auth]", "basic_auth"))
        } else {
            None
        }
    } else if token.len() >= 20 && has_mixed_secret_entropy(token) {
        Some((tok_start, end, "[REDACTED:bearer_token]", "bearer_token"))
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

fn scan_env_value_end(bytes: &[u8], val_start: usize) -> Option<usize> {
    if val_start >= bytes.len() {
        return None;
    }
    let first = bytes[val_start];
    if first == b'=' || first.is_ascii_whitespace() {
        return None;
    }
    let val_end = match first {
        q @ (b'"' | b'\'') => {
            let mut i = val_start + 1;
            while i < bytes.len() && bytes[i] != q && bytes[i] != b'\r' && bytes[i] != b'\n' {
                if q == b'"' && bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                i += 1;
            }
            if i < bytes.len() && bytes[i] == q {
                i + 1
            } else {
                i
            }
        }
        _ => {
            let mut i = val_start;
            let mut paren_depth = 0usize;
            let mut bracket_depth = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if b.is_ascii_whitespace() || matches!(b, b',' | b';' | b'}') {
                    break;
                }
                match b {
                    b'(' => paren_depth += 1,
                    b')' => {
                        if paren_depth == 0 {
                            break;
                        }
                        paren_depth -= 1;
                    }
                    b'[' => bracket_depth += 1,
                    b']' => {
                        if bracket_depth == 0 {
                            break;
                        }
                        bracket_depth -= 1;
                    }
                    _ => {}
                }
                i += 1;
            }
            i
        }
    };
    (val_end > val_start).then_some(val_end)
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
    let key = &ident_slice[..eq_rel];
    if !is_redactable_env_key(key) {
        return None;
    }
    let val_start = ws + prefix_len + rest_ws + eq_rel + 1;
    let val_end = scan_env_value_end(line.as_bytes(), val_start)?;
    if !line.is_char_boundary(val_start) || !line.is_char_boundary(val_end) {
        return None;
    }
    let unquoted = line[val_start..val_end]
        .trim_matches('"')
        .trim_matches('\'');
    if unquoted.len() < 8 || is_placeholder_secret_value(unquoted) {
        return None;
    }
    Some((val_start, val_end))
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
    if !is_redactable_env_key(key) {
        return None;
    }
    let val_start = k_end + 1;
    let val_end = scan_env_value_end(bytes, val_start)?;
    if !line.is_char_boundary(val_start) || !line.is_char_boundary(val_end) {
        return None;
    }
    let unquoted = line[val_start..val_end].trim_matches('"').trim_matches('\'');
    if unquoted.len() < 8 || is_placeholder_secret_value(unquoted) {
        return None;
    }
    Some((val_start, val_end))
}

struct RedactionWriter<'a> {
    input: &'a str,
    out: Option<String>,
    copied_up_to: usize,
    summary: RedactionSummary,
}

impl<'a> RedactionWriter<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            out: None,
            copied_up_to: 0,
            summary: RedactionSummary::default(),
        }
    }

    fn emit(&mut self, replace_start: usize, replace_end: usize, marker: &str, category: &'static str) {
        let buf = self
            .out
            .get_or_insert_with(|| String::with_capacity(self.input.len()));
        buf.push_str(&self.input[self.copied_up_to..replace_start]);
        buf.push_str(marker);
        self.copied_up_to = replace_end;
        self.summary.record(category);
    }

    fn scan_line_inline(&mut self, line_offset: usize, line: &str) {
        let bytes = line.as_bytes();
        let has_eq = bytes.contains(&b'=');
        let has_colon = bytes.contains(&b':');
        let has_url_auth = has_colon && bytes.contains(&b'@') && line.contains("://");
        let mut pos = 0usize;

        while pos < bytes.len() {
            let b = bytes[pos];
            if (b as usize) < 128 && FAST_PREFIX_BYTES[b as usize] && is_word_boundary_before(bytes, pos) {
                if let Some((end, marker, category)) = try_match_prefixed_key(line, pos) {
                    self.emit(line_offset + pos, line_offset + end, marker, category);
                    pos = end;
                    continue;
                }
            }
            if has_url_auth && is_url_scheme_start_byte(b) {
                if let Some((pass_start, pass_end)) = try_match_url_password(line, pos) {
                    self.emit(
                        line_offset + pass_start,
                        line_offset + pass_end,
                        "[REDACTED:url_password]",
                        "url_password",
                    );
                    pos = pass_end;
                    continue;
                }
            }
            if is_word_boundary_before(bytes, pos) {
                if matches!(b, b'b' | b'B') {
                    if let Some((tok_start, end, marker, category)) = try_match_auth_scheme(line, pos) {
                        self.emit(line_offset + tok_start, line_offset + end, marker, category);
                        pos = end;
                        continue;
                    }
                }
                if has_eq && (b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') {
                    if let Some((val_start, val_end)) = try_match_inline_env_secret(line, pos) {
                        self.emit(
                            line_offset + val_start,
                            line_offset + val_end,
                            "[REDACTED:env_secret]",
                            "env_secret",
                        );
                        pos = val_end;
                        continue;
                    }
                }
            }
            if has_colon
                && (matches!(b, b'"' | b'\'') || b.is_ascii_alphanumeric() || b == b'_')
            {
                if let Some((val_start, val_end)) = try_match_structured_kv_secret(line, pos) {
                    self.emit(
                        line_offset + val_start,
                        line_offset + val_end,
                        "[REDACTED:secret]",
                        "structured_secret",
                    );
                    pos = val_end;
                    continue;
                }
            }
            if b < 0x80 {
                if b.is_ascii_alphanumeric() || b == b'_' {
                    pos += 1;
                    while pos < bytes.len()
                        && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_')
                    {
                        pos += 1;
                    }
                } else {
                    pos += 1;
                }
            } else {
                pos += line[pos..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }

    fn finish(self) -> (String, RedactionSummary) {
        match self.out {
            Some(mut buf) => {
                buf.push_str(&self.input[self.copied_up_to..]);
                (buf, self.summary)
            }
            None => (self.input.to_string(), self.summary),
        }
    }
}

/// Redacts private keys, API tokens, Bearer tokens, and secret environment dumps from output text.
pub fn redact_secrets(input: &str) -> (String, RedactionSummary) {
    if input.is_empty() {
        return (String::new(), RedactionSummary::default());
    }

    let mut writer = RedactionWriter::new(input);
    let mut pos = 0usize;

    while pos < input.len() {
        let line_end = match input[pos..].find('\n') {
            Some(rel) => pos + rel,
            None => input.len(),
        };
        let has_nl = line_end < input.len();
        let line = &input[pos..line_end];

        let mut pem_search = 0usize;
        let mut matched_pem = false;
        let mut last_escaped_nl: Option<Option<usize>> = None;
        while let Some(rel) = line[pem_search..].find("-----BEGIN ") {
            let pem_rel = pem_search + rel;
            let esc_nl = *last_escaped_nl
                .get_or_insert_with(|| line.rfind("\\n").into_iter().chain(line.rfind("\\r")).max());
            let esc_nl_rel = esc_nl.and_then(|idx| idx.checked_sub(pem_rel));
            if let Some(end) =
                try_match_pem_block(input, pos + pem_rel, &line[..pem_rel], esc_nl_rel)
            {
                if pem_rel > 0 {
                    writer.scan_line_inline(pos, &line[..pem_rel]);
                }
                writer.emit(pos + pem_rel, end, "[REDACTED:private_key]", "private_key");
                pos = end;
                matched_pem = true;
                break;
            }
            pem_search = pem_rel + "-----BEGIN ".len();
        }
        if matched_pem {
            continue;
        }

        if line.as_bytes().contains(&b'=') {
            if let Some((val_start, val_end)) = try_match_secret_env_line(line) {
                writer.emit(
                    pos + val_start,
                    pos + val_end,
                    "[REDACTED:env_secret]",
                    "env_secret",
                );
                if val_end < line.len() {
                    writer.scan_line_inline(pos + val_end, &line[val_end..]);
                }
                pos = if has_nl { line_end + 1 } else { line_end };
                continue;
            }
        }

        writer.scan_line_inline(pos, line);
        pos = if has_nl { line_end + 1 } else { line_end };
    }

    writer.finish()
}

#[cfg(test)]
mod tests {
    use super::redact_secrets;

    #[test]
    fn redact_pem_block_swallows_footer_with_trailing_json_quote_and_comma() {
        let input = concat!(
            "{\"key\":\"-----BEGIN PRIVATE KEY-----\n",
            "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7\n",
            "-----END PRIVATE KEY-----\",",
            "\"ok\":true}",
        );
        let (out, summary) = redact_secrets(input);
        assert!(
            !out.contains("-----END PRIVATE KEY-----"),
            "PEM footer must be swallowed with the block: {out}"
        );
        assert!(out.contains("[REDACTED:private_key]\","), "{out}");
        assert!(out.ends_with("\"ok\":true}"), "{out}");
        assert!(summary.count >= 1);
    }

    #[test]
    fn redact_covers_ai_provider_prefixes() {
        for token in [
            "xai-abcdefgh",
            "fw_abcdefghijkl",
            "csk-abcdefghijkl",
            "pplx-abcdefghijkl",
        ] {
            let (out, summary) = redact_secrets(token);
            assert_eq!(out, "[REDACTED:api_key]", "token {token}");
            assert!(summary.count >= 1, "token {token}");
        }
        for token in [
            "ABSKabc+def/ghi=123456",
            "bedrock-api-key-abc+def/ghi=1234",
        ] {
            let (out, summary) = redact_secrets(token);
            assert_eq!(out, "[REDACTED:api_key]", "token {token}");
            assert!(summary.count >= 1, "token {token}");
        }
    }

    #[test]
    fn redact_secrets_handles_multi_redaction_chaining_utf8_and_crlf() {
        let clean = "plain text\r\ncafé\r\n";
        let (clean_out, clean_sum) = redact_secrets(clean);
        assert_eq!(clean_out, clean);
        assert_eq!(clean_sum.count, 0);

        let input = concat!(
            "\u{00e9}AKIAIOSFODNN7EXAMPLE and bearer AbCdEfGh12345678901234 and _API_KEY=supersecret99 2FA_SECRET=tokensecret88\r\n",
            "sk-1234567890AbCdEfGhIjKlMnOpQr -----BEGIN RSA PRIVATE KEY-----\r\n",
            "MIIEowIBAAKCAQEAn9\r\n",
            "-----END RSA PRIVATE KEY-----\r\n",
            "MY_TOKEN=envval12345678 trailing café ghp_abcdefghijklmnopqrstuvwxyz\r\n",
        );
        let (out, summary) = redact_secrets(input);
        assert_eq!(
            out,
            concat!(
                "\u{00e9}[REDACTED:api_key] and bearer [REDACTED:bearer_token] and _API_KEY=[REDACTED:env_secret] 2FA_SECRET=[REDACTED:env_secret]\r\n",
                "[REDACTED:api_key] [REDACTED:private_key]\r\n",
                "MY_TOKEN=[REDACTED:env_secret] trailing café [REDACTED:api_key]\r\n",
            )
        );
        assert_eq!(summary.count, 8);
        assert_eq!(summary.categories, vec!["api_key", "bearer_token", "env_secret", "private_key"]);
    }

    #[test]
    fn redact_pem_handles_varying_log_prefixes_and_short_final_line() {
        // 1. Colon-separated timestamp/tag prefix with nested `: ` and short final base64 line.
        let colon_log = concat!(
            "2027-01-01T12:00:00Z INFO svc: key: -----BEGIN RSA PRIVATE KEY-----\n",
            "2027-01-01T12:00:01Z INFO svc: key: MIIEowIBAAKCAQEAn9XyZ123\n",
            "2027-01-01T12:00:02Z INFO svc: key: abcd\n",
            "2027-01-01T12:00:03Z INFO svc: key: -----END RSA PRIVATE KEY-----\n",
            "2027-01-01T12:00:04Z INFO svc: done\n",
        );
        let (out, summary) = redact_secrets(colon_log);
        assert!(!out.contains("MIIEowIBAAKCAQEAn9XyZ123"), "{out}");
        assert!(!out.contains("abcd"), "{out}");
        assert!(!out.contains("END RSA PRIVATE KEY"), "{out}");
        assert!(out.contains("[REDACTED:private_key]"), "{out}");
        assert!(out.contains("done"), "{out}");
        assert_eq!(summary.count, 1);

        // 2. Pipe-delimited prefix with multiple `| ` fields and short final line before blank + END.
        let pipe_log = concat!(
            "2027-01-01 | req-1 | key | -----BEGIN PRIVATE KEY-----\n",
            "2027-01-01 | req-2 | key | MIIEvQIBADANBgkqhkiG9w0B\n",
            "2027-01-01 | req-3 | key | xyzw\n",
            "\n",
            "2027-01-01 | req-4 | key | -----END PRIVATE KEY-----\n",
            "2027-01-01 | req-5 | ok\n",
        );
        let (out, summary) = redact_secrets(pipe_log);
        assert!(!out.contains("MIIEvQIBADANBgkqhkiG9w0B"), "{out}");
        assert!(!out.contains("xyzw"), "{out}");
        assert!(!out.contains("END PRIVATE KEY"), "{out}");
        assert!(out.contains("[REDACTED:private_key]"), "{out}");
        assert!(out.contains("req-5 | ok"), "{out}");
        assert_eq!(summary.count, 1);

        // 3. Encrypted PEM with varying space/colon log prefixes on Proc-Type / DEK-Info lines.
        let encrypted_log = concat!(
            "2027-01-01 12:00:00 -----BEGIN RSA PRIVATE KEY-----\n",
            "2027-01-01 12:00:01 Proc-Type: 4,ENCRYPTED\n",
            "2027-01-01 12:00:02 INFO: DEK-Info: AES-128-CBC,0123456789ABCDEF0123456789ABCDEF\n",
            "2027-01-01 12:00:03 MIIEowIBAAKCAQEAn9XyZ123\n",
            "2027-01-01 12:00:04 abcd\n",
            "2027-01-01 12:00:05 -----END RSA PRIVATE KEY-----\n",
            "2027-01-01 12:00:06 after\n",
        );
        let (out, summary) = redact_secrets(encrypted_log);
        assert!(!out.contains("Proc-Type"), "{out}");
        assert!(!out.contains("DEK-Info"), "{out}");
        assert!(!out.contains("MIIEowIBAAKCAQEAn9XyZ123"), "{out}");
        assert!(!out.contains("abcd"), "{out}");
        assert!(!out.contains("END RSA PRIVATE KEY"), "{out}");
        assert!(out.contains("[REDACTED:private_key]"), "{out}");
        assert!(out.contains("after"), "{out}");
        assert_eq!(summary.count, 1);
    }

    #[test]
    fn redact_json_escaped_pem_skips_when_escaped_nl_only_precedes_header() {
        let no_after_esc = "prefix\\n-----BEGIN PRIVATE KEY----- trailing text";
        let (out, summary) = redact_secrets(no_after_esc);
        assert_eq!(out, no_after_esc);
        assert_eq!(summary.count, 0);

        let with_after_esc =
            r#"{"k":"-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY-----","ok":1}"#;
        let (out, summary) = redact_secrets(with_after_esc);
        assert_eq!(out, r#"{"k":"[REDACTED:private_key]","ok":1}"#);
        assert_eq!(summary.count, 1);
    }
}
