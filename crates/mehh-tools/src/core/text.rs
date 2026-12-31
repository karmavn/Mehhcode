use std::borrow::Cow;
use std::collections::HashSet;

/// LF-normalized replacement span (`start`/`end` are LF-normalized byte offsets
/// into the body, and `new_text` must be LF-normalized).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MatchedReplacement {
    pub start: usize,
    pub end: usize,
    pub new_text: String,
}

pub(crate) struct LineSpan<'a> {
    pub start: usize,
    pub end_excl_nl: usize,
    pub end_incl_nl: usize,
    pub has_nl: bool,
    pub text: &'a str,
}

pub(crate) fn split_lines_with_offsets(body_norm: &str) -> Vec<LineSpan<'_>> {
    let mut spans = Vec::new();
    let mut offset = 0usize;
    for part in body_norm.split_inclusive('\n') {
        let end_incl_nl = offset + part.len();
        let (has_nl, text) = match part.strip_suffix('\n') {
            Some(stripped) => (true, stripped),
            None => (false, part),
        };
        let end_excl_nl = offset + text.len();
        spans.push(LineSpan {
            start: offset,
            end_excl_nl,
            end_incl_nl,
            has_nl,
            text,
        });
        offset = end_incl_nl;
    }
    spans
}

const CLOSEST_HINT_MIN_SCORE: f64 = 0.4;
const FNV1A_OFFSET_BASIS: u32 = 0x811c_9dc5;
const FNV1A_PRIME: u32 = 0x0100_0193;
const BASE36_CHARS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

#[inline]
fn fold_fnv1a_to_tag(hash: u32) -> [u8; 2] {
    let v = (hash ^ (hash >> 16)) % (36 * 36);
    [
        BASE36_CHARS[(v / 36) as usize],
        BASE36_CHARS[(v % 36) as usize],
    ]
}

/// Computes a deterministic 2-character base36 FNV-1a tag for a single line,
/// ignoring trailing ASCII spaces, tabs, and CR bytes.
pub fn line_hash_tag(line: &str) -> [u8; 2] {
    let trimmed = line.trim_end_matches([' ', '\t', '\r']);
    let mut hash = FNV1A_OFFSET_BASIS;
    for &b in trimmed.as_bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    fold_fnv1a_to_tag(hash)
}

/// Formats a 1-indexed anchored line as `{line_no}#{tag}|{text}`.
pub fn format_anchored_line(line_no: usize, tag: [u8; 2], text: &str) -> String {
    format!("{line_no}#{}{}|{text}", tag[0] as char, tag[1] as char)
}

/// Parses an anchor string of the form `{line_no}#{tag}` (1-indexed line number
/// and 2 lowercase base36 characters).
pub fn parse_line_anchor(s: &str) -> Option<(usize, [u8; 2])> {
    let trimmed = s.trim();
    let (line_str, tag_str) = trimmed.split_once('#')?;
    if line_str.is_empty() || !line_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let line_no = line_str.parse::<usize>().ok()?;
    if line_no == 0 {
        return None;
    }
    let tag_bytes = tag_str.as_bytes();
    if tag_bytes.len() != 2
        || !tag_bytes
            .iter()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
    {
        return None;
    }
    Some((line_no, [tag_bytes[0], tag_bytes[1]]))
}

/// Streaming line hasher matching [`line_hash_tag`] across arbitrary chunk boundaries,
/// including trailing horizontal whitespace/CR runs spanning 64 KiB read chunks.
#[derive(Debug, Clone)]
pub struct StreamingLineHasher {
    committed_hash: u32,
    speculative_hash: u32,
}

impl Default for StreamingLineHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingLineHasher {
    pub fn new() -> Self {
        Self {
            committed_hash: FNV1A_OFFSET_BASIS,
            speculative_hash: FNV1A_OFFSET_BASIS,
        }
    }

    pub fn reset(&mut self) {
        self.committed_hash = FNV1A_OFFSET_BASIS;
        self.speculative_hash = FNV1A_OFFSET_BASIS;
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if matches!(b, b' ' | b'\t' | b'\r') {
                self.speculative_hash ^= u32::from(b);
                self.speculative_hash = self.speculative_hash.wrapping_mul(FNV1A_PRIME);
            } else {
                self.committed_hash = self.speculative_hash;
                self.committed_hash ^= u32::from(b);
                self.committed_hash = self.committed_hash.wrapping_mul(FNV1A_PRIME);
                self.speculative_hash = self.committed_hash;
            }
        }
    }

    pub fn finish_line(&mut self) -> [u8; 2] {
        let tag = fold_fnv1a_to_tag(self.committed_hash);
        self.reset();
        tag
    }
}

fn has_anchor_prefix(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut any_nonzero = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        if bytes[i] != b'0' {
            any_nonzero = true;
        }
        i += 1;
    }
    if i == 0 || !any_nonzero {
        return false;
    }
    bytes.get(i) == Some(&b'#')
        && bytes
            .get(i + 1)
            .is_some_and(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        && bytes
            .get(i + 2)
            .is_some_and(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        && bytes.get(i + 3) == Some(&b'|')
}

/// Returns true if `text` appears to contain echoed `N#xx|` prefixes copied from `ReadTool`,
/// while allowing edits when `original_file` itself already uses that line-prefix format.
pub(crate) fn looks_like_echoed_anchors(text: &str, original_file: &str) -> bool {
    if text.is_empty() || original_file.lines().any(has_anchor_prefix) {
        return false;
    }
    let mut total = 0usize;
    let mut matched = 0usize;
    let mut first_matched = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let is_match = has_anchor_prefix(line);
        if total == 0 {
            first_matched = is_match;
        }
        total += 1;
        if is_match {
            matched += 1;
        }
    }
    matched > 0 && (first_matched || matched.saturating_mul(2) >= total)
}

pub(crate) fn split_bom(s: &str) -> (&str, &str) {
    mehh_ai::split_utf8_bom(s)
}

pub(crate) fn normalize_crlf_cow(s: &str) -> Cow<'_, str> {
    if s.contains("\r\n") {
        Cow::Owned(s.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(s)
    }
}

pub(crate) fn apply_replacements_to_original(
    original: &str,
    replacements: &[MatchedReplacement],
) -> Result<String, String> {
    let crlf_indices: Vec<usize> = original
        .match_indices("\r\n")
        .map(|(idx, _)| idx)
        .collect();
    let normalized_len = original.len().saturating_sub(crlf_indices.len());
    let mut crlf_before = 0usize;
    let mut next_crlf_idx = 0usize;

    let mut to_original = |offset: usize| -> usize {
        while next_crlf_idx < crlf_indices.len() && crlf_indices[next_crlf_idx] - crlf_before < offset
        {
            crlf_before += 1;
            next_crlf_idx += 1;
        }
        offset + crlf_before
    };

    // Find the terminator of the line containing `offset`, ignoring newline
    // bytes inside string/char literals. A plain `find('\n')` can pick up the
    // CRLF inside `let s = "\r\n";` and wrongly rewrite new_text to CRLF.
    let get_line_ending_at = |content: &str, offset: usize| -> &'static str {
        let bytes = content.as_bytes();
        if offset == bytes.len() && offset > 0 && bytes[offset - 1] == b'\n' {
            return if offset >= 2 && bytes[offset - 2] == b'\r' {
                "\r\n"
            } else {
                "\n"
            };
        }
        let line_start = content[..offset].rfind('\n').map_or(0, |pos| pos + 1);
        let mut i = line_start;
        let mut quote: Option<u8> = None;
        let mut raw_hashes: Option<usize> = None;
        let mut block_comment = false;
        let mut escaped = false;

        while i < bytes.len() {
            let byte = bytes[i];
            let next = bytes.get(i + 1).copied();
            if block_comment {
                if byte == b'*' && next == Some(b'/') {
                    block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if let Some(hashes) = raw_hashes {
                if byte == b'"' && (1..=hashes).all(|h| bytes.get(i + h) == Some(&b'#')) {
                    raw_hashes = None;
                    i += 1 + hashes;
                } else {
                    i += 1;
                }
                continue;
            }
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match byte {
                b'/' if next == Some(b'/') => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'/' if next == Some(b'*') => {
                    let limit = bytes.len().min(i + 4096);
                    let mut j = i + 2;
                    let mut closed = false;
                    while j + 1 < limit {
                        if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                            closed = true;
                            break;
                        }
                        j += 1;
                    }
                    if closed {
                        block_comment = true;
                    }
                    i += 2;
                }
                b'#' if (i == line_start || bytes[i - 1].is_ascii_whitespace())
                    && !matches!(next, Some(b'[' | b'!')) =>
                {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                }
                b'r' | b'b' | b'c' => {
                    let prev_ok = i == line_start
                        || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                    let mut j = i + 1;
                    let mut valid_raw = prev_ok;
                    if byte != b'r' {
                        if bytes.get(j) == Some(&b'r') {
                            j += 1;
                        } else {
                            valid_raw = false;
                        }
                    }
                    if valid_raw {
                        let start_hashes = j;
                        while bytes.get(j) == Some(&b'#') {
                            j += 1;
                        }
                        if bytes.get(j) == Some(&b'"') {
                            let hashes = j - start_hashes;
                            let limit = bytes.len().min(j + 1 + 4096);
                            let mut k = j + 1;
                            let mut closed = false;
                            while k < limit {
                                if bytes[k] == b'"'
                                    && (1..=hashes).all(|h| bytes.get(k + h) == Some(&b'#'))
                                {
                                    closed = true;
                                    break;
                                }
                                k += 1;
                            }
                            if closed {
                                raw_hashes = Some(hashes);
                                i = j + 1;
                                continue;
                            }
                        }
                    }
                    i += 1;
                }
                b'"' => {
                    let limit = bytes.len().min(i + 4096);
                    let mut j = i + 1;
                    let mut esc = false;
                    let mut closed = false;
                    while j < limit {
                        if esc {
                            esc = false;
                        } else if bytes[j] == b'\\' {
                            esc = true;
                        } else if bytes[j] == b'"' {
                            closed = true;
                            break;
                        }
                        j += 1;
                    }
                    if closed {
                        quote = Some(byte);
                    }
                    i += 1;
                }
                b'\'' => {
                    // Closed same-line `'...'` covers Rust char literals ('"', '\'', '\n')
                    // and JS/Python/SQL/Shell single-quoted strings ('say "hi').
                    // Unclosed quotes (Rust lifetimes `&'a`, `<'a`, `'static`, labels
                    // `'outer:`, comments `// don't`) stay literal so they never swallow `\n`.
                    let is_rust_lifetime_prefix =
                        i > line_start && matches!(bytes[i - 1], b'&' | b'<');
                    let mut next_idx = i + 1;
                    if !is_rust_lifetime_prefix {
                        let mut j = i + 1;
                        let mut esc = false;
                        while j < bytes.len() && bytes[j] != b'\n' {
                            if esc {
                                esc = false;
                            } else if bytes[j] == b'\\' {
                                esc = true;
                            } else if bytes[j] == b'\'' {
                                next_idx = j + 1;
                                break;
                            }
                            j += 1;
                        }
                    }
                    i = next_idx;
                }
                b'\n' => {
                    return if i > line_start && bytes[i - 1] == b'\r' {
                        "\r\n"
                    } else {
                        "\n"
                    };
                }
                _ => i += 1,
            }
        }

        // Last line has no terminator: use the file's dominant style.
        if crlf_indices.is_empty() {
            return "\n";
        }
        let crlf_count = crlf_indices.len();
        let lf_count = content.as_bytes().iter().filter(|&&b| b == b'\n').count();
        if crlf_count.saturating_mul(2) > lf_count {
            "\r\n"
        } else {
            "\n"
        }
    };

    let mut parts = String::with_capacity(original.len());
    let mut position = 0usize;
    let mut prev_norm_end = 0usize;

    for m in replacements {
        if m.start > m.end {
            return Err(format!(
                "Invalid replacement span: start ({}) exceeds end ({})",
                m.start, m.end
            ));
        }
        if m.start < prev_norm_end {
            return Err(format!(
                "Overlapping or unsorted replacement span: {} < {}",
                m.start, prev_norm_end
            ));
        }
        if m.end > normalized_len {
            return Err(format!(
                "Replacement span end ({}) exceeds normalized length ({})",
                m.end, normalized_len
            ));
        }
        let start = to_original(m.start);
        let end = to_original(m.end);
        if start < position
            || start > end
            || end > original.len()
            || !original.is_char_boundary(start)
            || !original.is_char_boundary(end)
        {
            return Err(format!(
                "Invalid replacement byte boundary: [{start}..{end}] in {} bytes",
                original.len()
            ));
        }
        parts.push_str(&original[position..start]);
        let ending = get_line_ending_at(original, start);
        if ending == "\n" {
            parts.push_str(&m.new_text);
        } else {
            parts.push_str(&normalize_crlf_cow(&m.new_text).replace('\n', ending));
        }
        position = end;
        prev_norm_end = m.end;
    }
    parts.push_str(&original[position..]);
    Ok(parts)
}

fn fill_char_bigrams(s: &str, chars: &mut Vec<char>, out: &mut HashSet<(char, char)>) {
    chars.clear();
    chars.extend(s.chars());
    out.clear();
    for w in chars.windows(2) {
        out.insert((w[0], w[1]));
    }
}

fn line_similarity(
    a: &str,
    b: &str,
    a_bigrams: &HashSet<(char, char)>,
    b_chars: &mut Vec<char>,
    b_bigrams: &mut HashSet<(char, char)>,
) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    if b.contains(a) || a.contains(b) {
        let a_len = if a.is_ascii() { a.len() } else { a.chars().count() };
        let b_len = if b.is_ascii() { b.len() } else { b.chars().count() };
        let min_len = a_len.min(b_len) as f64;
        let max_len = a_len.max(b_len) as f64;
        return (min_len / max_len).max(0.6);
    }
    if a_bigrams.is_empty() {
        return 0.0;
    }
    fill_char_bigrams(b, b_chars, b_bigrams);
    if b_bigrams.is_empty() {
        return 0.0;
    }
    let shared = a_bigrams.intersection(b_bigrams).count() as f64;
    (2.0 * shared) / ((a_bigrams.len() + b_bigrams.len()) as f64)
}

pub(crate) fn closest_line_hint(content: &str, old_norm: &str) -> Option<String> {
    let target = old_norm.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut target_chars = Vec::new();
    let mut target_bigrams = HashSet::new();
    fill_char_bigrams(target, &mut target_chars, &mut target_bigrams);
    let mut b_chars = Vec::new();
    let mut b_bigrams = HashSet::new();
    let lines: Vec<&str> = content.lines().collect();
    let mut best: Option<(usize, f64)> = None;
    for (idx, line) in lines.iter().enumerate() {
        let candidate = line.trim();
        if candidate.is_empty() {
            continue;
        }
        let score = line_similarity(target, candidate, &target_bigrams, &mut b_chars, &mut b_bigrams);
        if score >= CLOSEST_HINT_MIN_SCORE && best.is_none_or(|(_, best_s)| score > best_s) {
            best = Some((idx, score));
        }
    }
    best.map(|(best_idx, _)| {
        let start = best_idx.saturating_sub(3);
        let end = (best_idx + 4).min(lines.len());
        let mut window = String::new();
        for (i, &line) in lines[start..end].iter().enumerate() {
            if i > 0 {
                window.push('\n');
            }
            let tag = line_hash_tag(line);
            let clipped: String = line.chars().take(200).collect();
            window.push_str(&format_anchored_line(start + i + 1, tag, &clipped));
        }
        format!("Closest match near line {}:\n{window}", best_idx + 1)
    })
}

/// Zero-allocation ASCII case-insensitive substring check.
#[inline]
pub(crate) fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if haystack.len() < nlen {
        return false;
    }
    let first = needle_lower[0].to_ascii_lowercase();
    let limit = haystack.len() - nlen;
    let mut i = 0;
    while i <= limit {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i + 1..i + nlen].eq_ignore_ascii_case(&needle_lower[1..])
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Deterministic case-insensitive sort with exact-case tie-breaker and a
/// zero-allocation ASCII fast path.
pub(crate) fn cmp_case_insensitive_deterministic(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (&ba, &bb) in a.as_bytes().iter().zip(b.as_bytes()) {
            let cmp = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if cmp != std::cmp::Ordering::Equal {
                return cmp;
            }
        }
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    } else {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    }
}

pub(crate) fn sort_strings_case_insensitive_deterministic(entries: &mut [String]) {
    if entries.iter().all(|s| s.is_ascii()) {
        entries.sort_by(|a, b| cmp_case_insensitive_deterministic(a, b));
    } else {
        entries.sort_by_cached_key(|s| (s.to_lowercase(), s.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_replacements_to_original_rejects_overlapping_or_out_of_bounds_without_panicking() {
        let orig = "é\r\nbeta\r\ngamma\r\n";

        // Inverted span
        let err = apply_replacements_to_original(
            orig,
            &[MatchedReplacement {
                start: 4,
                end: 2,
                new_text: "x".into(),
            }],
        )
        .unwrap_err();
        assert!(err.contains("exceeds end"), "got: {err}");

        // Overlapping / unsorted spans
        let err = apply_replacements_to_original(
            orig,
            &[
                MatchedReplacement {
                    start: 3,
                    end: 7,
                    new_text: "x".into(),
                },
                MatchedReplacement {
                    start: 5,
                    end: 8,
                    new_text: "y".into(),
                },
            ],
        )
        .unwrap_err();
        assert!(err.contains("Overlapping"), "got: {err}");

        // Out-of-bounds end
        let err = apply_replacements_to_original(
            orig,
            &[MatchedReplacement {
                start: 0,
                end: 999,
                new_text: "x".into(),
            }],
        )
        .unwrap_err();
        assert!(err.contains("exceeds normalized length"), "got: {err}");

        // Invalid UTF-8 char boundary inside multi-byte 'é'
        let err = apply_replacements_to_original(
            orig,
            &[MatchedReplacement {
                start: 1,
                end: 2,
                new_text: "x".into(),
            }],
        )
        .unwrap_err();
        assert!(err.contains("byte boundary"), "got: {err}");

        // Valid CRLF + multi-byte UTF-8 replacement preserves CRLF
        let beta_start = "é\n".len();
        let beta_end = beta_start + "beta".len();
        let ok = apply_replacements_to_original(
            orig,
            &[MatchedReplacement {
                start: beta_start,
                end: beta_end,
                new_text: "BETA\nB2".into(),
            }],
        )
        .unwrap();
        assert_eq!(ok, "é\r\nBETA\r\nB2\r\ngamma\r\n");

        // Passing \r\n inside new_text into a CRLF file does not double to \r\r\n
        let crlf_new = apply_replacements_to_original(
            orig,
            &[MatchedReplacement {
                start: beta_start,
                end: beta_end,
                new_text: "X\r\nY".into(),
            }],
        )
        .unwrap();
        assert_eq!(crlf_new, "é\r\nX\r\nY\r\ngamma\r\n");

        // Empty original + zero-length insertion at 0..0
        assert_eq!(
            apply_replacements_to_original(
                "",
                &[MatchedReplacement {
                    start: 0,
                    end: 0,
                    new_text: "hello\n".into(),
                }]
            )
            .unwrap(),
            "hello\n"
        );

        // Trailing bare \r + zero-length insertions at offset 0, CRLF boundary, and EOF
        let bare = "a\r\nb\r";
        let ins = apply_replacements_to_original(
            bare,
            &[
                MatchedReplacement {
                    start: 0,
                    end: 0,
                    new_text: "START:".into(),
                },
                MatchedReplacement {
                    start: 1,
                    end: 1,
                    new_text: ":MID".into(),
                },
                MatchedReplacement {
                    start: 4,
                    end: 4,
                    new_text: ":END".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(ins, "START:a:MID\r\nb\r:END");

        // Dominant CRLF file with one bare LF string literal still uses CRLF when appending at EOF.
        let mixed_crlf = "a\r\nb = \"x\ny\";\r\nc\r\n";
        let mixed_norm = normalize_crlf_cow(mixed_crlf);
        let appended = apply_replacements_to_original(
            mixed_crlf,
            &[MatchedReplacement {
                start: mixed_norm.len(),
                end: mixed_norm.len(),
                new_text: "d\ne\n".into(),
            }],
        )
        .unwrap();
        assert_eq!(appended, "a\r\nb = \"x\ny\";\r\nc\r\nd\r\ne\r\n");

        // Exact 50/50 CRLF vs LF tie (e.g. LF file without trailing newline containing one `\r\n`
        // inside a string literal) must preserve LF instead of converting appended text to CRLF.
        let tied_lf = "a\nlet s = \"\r\n\";";
        let tied_norm = normalize_crlf_cow(tied_lf);
        let tied_appended = apply_replacements_to_original(
            tied_lf,
            &[MatchedReplacement {
                start: tied_norm.len(),
                end: tied_norm.len(),
                new_text: "\nb\nc\n".into(),
            }],
        )
        .unwrap();
        assert_eq!(tied_appended, "a\nlet s = \"\r\n\";\nb\nc\n");

        // Unmatched '"' in a comment line must NOT swallow '\n' into a later CRLF line.
        let comment_quote = "// unmatched \" quote in comment\nTARGET = 1\r\nb\r\n";
        let start = comment_quote.find("TARGET").unwrap();
        let end = start + "TARGET = 1".len();
        let edited = apply_replacements_to_original(
            comment_quote,
            &[MatchedReplacement {
                start,
                end,
                new_text: "X\nY".into(),
            }],
        )
        .unwrap();
        assert!(edited.contains("X\r\nY\r\n"), "got: {edited:?}");

        // Specifically: edit starts ON the line with unmatched '"' and file is predominantly CRLF:
        let lf_comment = "// unmatched \" quote\nTARGET = 1\r\n// later\r\n";
        let s2 = lf_comment.find("// unmatched").unwrap();
        let e2 = s2 + "// unmatched \" quote".len();
        let edited2 = apply_replacements_to_original(
            lf_comment,
            &[MatchedReplacement {
                start: s2,
                end: e2,
                new_text: "// line1\n// line2".into(),
            }],
        )
        .unwrap();
        assert_eq!(edited2, "// line1\n// line2\nTARGET = 1\r\n// later\r\n");

        // Block comment /* "unclosed */ must not poison following line endings or quotes.
        let blk = "/* \"unclosed */\nTARGET = 1\r\n// tail\r\n";
        let bs = blk.find("/*").unwrap();
        let be = blk.find("*/").unwrap() + 2;
        let blk_edited = apply_replacements_to_original(
            blk,
            &[MatchedReplacement {
                start: bs,
                end: be,
                new_text: "// c1\n// c2".into(),
            }],
        )
        .unwrap();
        assert_eq!(blk_edited, "// c1\n// c2\nTARGET = 1\r\n// tail\r\n");
    }

    #[test]
    fn line_hash_and_streaming_hasher_match_across_chunk_boundaries() {
        let samples = [
            "",
            "   ",
            "fn main() {",
            "  let x = 42;   \t\r",
            &format!("{}   \t   {}", "x".repeat(70_000), "end\t "),
            &format!("prefix\t   \t{}   ", " ".repeat(5000)),
        ];
        for sample in samples {
            let expected = line_hash_tag(sample);
            assert!(expected
                .iter()
                .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase()));

            // 1-byte chunks
            let mut h1 = StreamingLineHasher::new();
            for chunk in sample.as_bytes().chunks(1) {
                h1.feed(chunk);
            }
            assert_eq!(h1.finish_line(), expected, "1-byte mismatch for {sample:?}");

            // Arbitrary odd chunks
            let mut h7 = StreamingLineHasher::new();
            for chunk in sample.as_bytes().chunks(7) {
                h7.feed(chunk);
            }
            assert_eq!(h7.finish_line(), expected, "7-byte mismatch for {sample:?}");
        }
        assert_eq!(line_hash_tag("let a = 1;  \t\r"), line_hash_tag("let a = 1;"));
        assert_ne!(line_hash_tag("  let a = 1;"), line_hash_tag("let a = 1;"));
    }

    #[test]
    fn parse_line_anchor_and_echoed_guard_and_closest_hint() {
        assert_eq!(parse_line_anchor("12#k9"), Some((12, *b"k9")));
        assert_eq!(parse_line_anchor(" 1#0z "), Some((1, *b"0z")));
        assert_eq!(parse_line_anchor("0#ab"), None);
        assert_eq!(parse_line_anchor("1#A0"), None);
        assert_eq!(parse_line_anchor("1#abc"), None);
        assert_eq!(parse_line_anchor("foo#ab"), None);

        assert!(looks_like_echoed_anchors("12#k9|fn foo() {}\n13#m2|}", "fn foo() {}\n}\n"));
        assert!(looks_like_echoed_anchors("4#0a|return 1;", "fn x() {\n  return 0;\n}"));
        assert!(!looks_like_echoed_anchors(
            "12#k9|example",
            "12#k9|existing anchored doc line\n"
        ));
        assert!(!looks_like_echoed_anchors("fn foo() {}\n", "fn foo() {}\n"));

        let body = "alpha\nbeta\ngamma\ntarget_function_name(x)\ndelta\nepsilon\nzeta\n";
        let hint = closest_line_hint(body, "target_function_name(y)").unwrap();
        assert!(hint.contains("Closest match near line 4:"));
        assert!(hint.contains(&format_anchored_line(1, line_hash_tag("alpha"), "alpha")));
        assert!(hint.contains(&format_anchored_line(4, line_hash_tag("target_function_name(x)"), "target_function_name(x)")));
        assert!(hint.contains(&format_anchored_line(7, line_hash_tag("zeta"), "zeta")));
    }
}
