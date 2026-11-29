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

const CLOSEST_HINT_MIN_SCORE: f64 = 0.4;

pub(crate) fn split_bom(s: &str) -> (&str, &str) {
    if let Some(stripped) = s.strip_prefix('\u{feff}') {
        ("\u{feff}", stripped)
    } else {
        ("", s)
    }
}

pub(crate) fn normalize_crlf_cow(s: &str) -> Cow<'_, str> {
    if s.contains("\r\n") {
        Cow::Owned(s.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(s)
    }
}

/// Normalizes CRLF line endings and strips trailing horizontal whitespace per line.
pub fn normalize_for_fuzzy_match(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut first = true;
    for line in s.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim_end_matches([' ', '\t']);
        if !first {
            out.push('\n');
        }
        first = false;
        out.push_str(trimmed);
    }
    out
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
        let line_start = content[..offset].rfind('\n').map_or(0, |pos| pos + 1);
        let bytes = content.as_bytes();
        let mut i = line_start;
        let mut quote: Option<u8> = None;
        let mut escaped = false;

        while i < bytes.len() {
            let byte = bytes[i];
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
                b'"' => {
                    quote = Some(byte);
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
        if crlf_count == lf_count {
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
    let mut best: Option<(usize, f64, &str)> = None;
    for (idx, line) in content.lines().enumerate() {
        let candidate = line.trim();
        if candidate.is_empty() {
            continue;
        }
        let score = line_similarity(target, candidate, &target_bigrams, &mut b_chars, &mut b_bigrams);
        if score >= CLOSEST_HINT_MIN_SCORE && best.is_none_or(|(_, best_s, _)| score > best_s) {
            best = Some((idx + 1, score, candidate));
        }
    }
    best.map(|(line_num, _, preview)| {
        let clipped: String = preview.chars().take(120).collect();
        format!("Closest match near line {line_num}: `{clipped}`")
    })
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
    }
}
