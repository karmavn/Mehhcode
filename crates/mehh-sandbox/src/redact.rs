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

fn is_non_secret_aws_config_key(key: &str) -> bool {
    matches!(
        key,
        "AWS_REGION"
            | "AWS_DEFAULT_REGION"
            | "AWS_PROFILE"
            | "AWS_DEFAULT_PROFILE"
            | "AWS_STS_REGIONAL_ENDPOINTS"
            | "AWS_SDK_LOAD_CONFIG"
            | "AWS_CONFIG_FILE"
            | "AWS_SHARED_CREDENTIALS_FILE"
            | "AWS_EC2_METADATA_DISABLED"
            | "AWS_MAX_ATTEMPTS"
            | "AWS_RETRY_MODE"
    )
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

fn is_pem_meta_line(trimmed: &str) -> bool {
    trimmed.starts_with("Proc-Type:") || trimmed.starts_with("DEK-Info:")
}

fn is_pem_base64_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

fn try_match_pem_block(input: &str, pos: usize, line_prefix: &str) -> Option<usize> {
    let slice = &input[pos..];
    let after_begin = slice.strip_prefix("-----BEGIN ")?;
    let header_line_end = slice.find('\n').unwrap_or(slice.len());
    let header_line = slice[..header_line_end].trim_end_matches('\r');
    let after_begin_line = &after_begin[..header_line_end.saturating_sub(11).min(after_begin.len())];
    let (label, rest_on_line) = after_begin_line.split_once("-----")?;
    if !label.ends_with("PRIVATE KEY") {
        return None;
    }
    let end_marker = format!("-----END {label}-----");
    let header_after_len = 11 + label.len() + 5;
    if let Some(inline_rel) = rest_on_line.find(&end_marker) {
        let end_offset = pos + header_after_len + inline_rel + end_marker.len();
        return input.is_char_boundary(end_offset).then_some(end_offset);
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
        let unprefixed = if !line_prefix.is_empty() {
            line.strip_prefix(line_prefix).unwrap_or(line)
        } else {
            line
        };
        let trimmed = unprefixed.trim();
        if trimmed == end_marker {
            if let Some(rel) = line.find(&end_marker) {
                scan_end = cur + rel + end_marker.len();
            } else {
                scan_end = next_nl;
            }
            break;
        }
        if !in_body && !saw_header_blank && is_pem_meta_line(trimmed) {
            saw_meta = true;
            scan_end = next_nl;
        } else if !in_body && saw_meta && !saw_header_blank && trimmed.is_empty() {
            // Encrypted PEM headers allow one blank separator line before base64 body,
            // committed only if base64 lines actually follow.
            saw_header_blank = true;
        } else if is_pem_base64_line(trimmed) {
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
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b',' | b')' | b';' | b'}' | b']')
            {
                if matches!(bytes[i], b'(' | b'[') {
                    return None;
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
        let mut pos = 0usize;

        while pos < bytes.len() {
            let b = bytes[pos];
            if is_word_boundary_before(bytes, pos) {
                if matches!(b, b's' | b'g' | b'x' | b'A' | b'h') {
                    if let Some(end) = try_match_prefixed_key(line, pos) {
                        self.emit(
                            line_offset + pos,
                            line_offset + end,
                            "[REDACTED:api_key]",
                            "api_key",
                        );
                        pos = end;
                        continue;
                    }
                }
                if matches!(b, b'b' | b'B') {
                    if let Some((tok_start, end)) = try_match_bearer(line, pos) {
                        self.emit(
                            line_offset + tok_start,
                            line_offset + end,
                            "[REDACTED:bearer_token]",
                            "bearer_token",
                        );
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

        if let Some(pem_rel) = line.find("-----BEGIN ") {
            if let Some(end) = try_match_pem_block(input, pos + pem_rel, &line[..pem_rel]) {
                if pem_rel > 0 {
                    writer.scan_line_inline(pos, &line[..pem_rel]);
                }
                writer.emit(pos + pem_rel, end, "[REDACTED:private_key]", "private_key");
                pos = end;
                continue;
            }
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
}
