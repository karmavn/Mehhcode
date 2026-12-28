use std::borrow::Cow;

/// Splits a single leading UTF-8 BOM (`\u{feff}`), returning `(bom_prefix, rest)`.
pub fn split_utf8_bom(s: &str) -> (&str, &str) {
    if let Some(rest) = s.strip_prefix('\u{feff}') {
        ("\u{feff}", rest)
    } else {
        ("", s)
    }
}

/// Strips a single leading UTF-8 BOM (`\u{feff}`) if present.
pub fn strip_utf8_bom(s: &str) -> &str {
    split_utf8_bom(s).1
}

/// Strips NUL (`\0`) bytes from a string while preserving all valid UTF-8 and literal `\uD800`..`\uDFFF` text verbatim.
///
/// Rust `&str` is guaranteed to be valid UTF-8 and cannot contain raw UTF-16 surrogate code units.
pub fn sanitize_surrogates_cow(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&0) {
        Cow::Borrowed(input)
    } else {
        Cow::Owned(input.replace('\0', ""))
    }
}

/// Largest byte index <= `idx` that lies on a UTF-8 character boundary.
pub fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Returns the longest UTF-8-safe prefix of `s` fitting within `max_bytes`.
pub fn clip_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    &s[..floor_char_boundary(s, max_bytes)]
}

/// Returns the longest UTF-8-safe suffix of `s` fitting within `max_bytes`.
pub fn clip_utf8_suffix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let min_start = s.len().saturating_sub(max_bytes);
    let mut start = min_start;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Keeps at most `max_bytes` bytes from the start of `s`, on a UTF-8 char boundary,
/// appending `notice` when anything was dropped.
pub fn truncate_head(s: &str, max_bytes: usize, notice: &str) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let cut = floor_char_boundary(s, max_bytes);
    let mut out = String::with_capacity(cut + notice.len());
    out.push_str(&s[..cut]);
    out.push_str(notice);
    out
}

/// Truncates `text` to at most `max_bytes`, keeping space for `"..."` when truncated.
pub fn truncate_utf8_with_ellipsis(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    if max_bytes < 3 {
        return clip_utf8_prefix(&text, max_bytes).to_string();
    }
    let end = floor_char_boundary(&text, max_bytes - 3);
    format!("{}...", &text[..end])
}

/// Truncates large text in the middle, preserving head and tail with a line/token header.
pub fn truncate_middle(text: &str, max_bytes: usize) -> Option<String> {
    if text.len() <= max_bytes {
        return None;
    }
    let total_bytes = text.len();
    let head_end = floor_char_boundary(text, max_bytes / 2);
    let mut tail_start = total_bytes.saturating_sub(max_bytes - max_bytes / 2);
    while tail_start < total_bytes && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let removed_chars = text[head_end..tail_start].chars().count();
    let lines = text.split('\n').count() - if text.ends_with('\n') { 1 } else { 0 };
    let tokens = total_bytes.div_ceil(4);

    Some(format!(
        "Warning: truncated output (original token count: {tokens})\nTotal output lines: {lines}\n\n{head}\u{2026}{removed_chars} chars truncated\u{2026}{tail}"
    ))
}

/// Returns the byte offset of the `char_count`-th Unicode scalar value (or `s.len()`).
pub fn byte_index_at_char(s: &str, char_count: usize) -> usize {
    if char_count == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_count)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len())
}

/// Returns the byte offset starting `tail_chars` Unicode scalar values from the end of `s`.
pub fn byte_index_at_char_from_end(s: &str, tail_chars: usize) -> usize {
    if tail_chars == 0 {
        return s.len();
    }
    s.char_indices()
        .rev()
        .nth(tail_chars - 1)
        .map(|(idx, _)| idx)
        .unwrap_or(0)
}

/// Truncates `s` by Unicode scalar count to fit `max_chars` including `suffix`.
pub fn truncate_chars_with_suffix(
    s: &str,
    max_chars: usize,
    suffix: &str,
    trim_end_before_suffix: bool,
) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let suffix_chars = suffix.chars().count();
    if max_chars < suffix_chars {
        let cut = byte_index_at_char(s, max_chars);
        return s[..cut].to_string();
    }
    let keep = max_chars - suffix_chars;
    let byte_end = byte_index_at_char(s, keep);
    let prefix = if trim_end_before_suffix {
        s[..byte_end].trim_end()
    } else {
        &s[..byte_end]
    };
    format!("{prefix}{suffix}")
}

/// Truncates `s` to at most `max_chars` with `"..."` when longer than `max_chars` (or hard-cuts if `max_chars <= 3`).
pub fn truncate_with_ellipsis(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        let cut = byte_index_at_char(s, max_chars);
        return s[..cut].to_string();
    }
    truncate_chars_with_suffix(s, max_chars, "...", true)
}

pub const MAX_ESCAPE_SEQ_CHARS: usize = 1024;

pub fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub fn is_c1_or_bidi_control(c: char) -> bool {
    matches!(c, '\u{0080}'..='\u{009F}') || is_bidi_control(c)
}

fn skip_csi_seq(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let mut steps = 0usize;
    while let Some(&nc) = chars.peek() {
        if ('\u{0020}'..='\u{007e}').contains(&nc) {
            chars.next();
            steps += 1;
            if ('@'..='~').contains(&nc) || steps >= MAX_ESCAPE_SEQ_CHARS {
                break;
            }
        } else {
            break;
        }
    }
}

fn skip_string_terminated_seq(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let mut steps = 0usize;
    while let Some(&nc) = chars.peek() {
        if nc == '\n' || nc == '\r' {
            break;
        }
        chars.next();
        steps += 1;
        if nc == '\x07' || nc == '\u{009C}' {
            break;
        }
        if nc == '\x1b' && chars.peek() == Some(&'\\') {
            chars.next();
            break;
        }
        if steps >= MAX_ESCAPE_SEQ_CHARS {
            break;
        }
    }
}

/// Strips ANSI/CSI/OSC/DCS/APC/PM/SOS/charset escape sequences, bidi overrides, and control chars.
pub fn strip_ansi_control_and_bidi(
    raw: &str,
    preserve_newlines_tabs: bool,
    preserve_cr: bool,
) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ <params/intermediates> <final byte 0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    skip_csi_seq(&mut chars);
                }
                // OSC / DCS / SOS / PM / APC: terminated by BEL, ST (ESC \), or C1 ST (0x9C)
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    skip_string_terminated_seq(&mut chars);
                }
                // 3-char charset designator sequences: ESC ( X, ESC ) X, ESC * X, ESC + X,
                // plus ISO-2022 96-char / coding-system designators ESC -/./ / % X
                Some('(' | ')' | '*' | '+' | '-' | '.' | '/' | '%') => {
                    chars.next();
                    if let Some(&nc) = chars.peek() {
                        if ('\u{0020}'..='\u{007e}').contains(&nc) {
                            chars.next();
                        }
                    }
                }
                // Other 2-byte ESC sequence
                Some(nc) if (' '..='~').contains(&nc) => {
                    chars.next();
                }
                _ => {}
            }
            continue;
        }
        // C1 CSI (0x9B)
        if c == '\u{009B}' {
            skip_csi_seq(&mut chars);
            continue;
        }
        // C1 DCS (0x90), SOS (0x98), OSC (0x9D), PM (0x9E), APC (0x9F)
        if matches!(
            c,
            '\u{0090}' | '\u{0098}' | '\u{009D}' | '\u{009E}' | '\u{009F}'
        ) {
            skip_string_terminated_seq(&mut chars);
            continue;
        }
        if is_bidi_control(c) {
            continue;
        }
        if c == '\r' {
            if preserve_cr {
                out.push('\r');
            }
            continue;
        }
        let code = c as u32;
        if (preserve_newlines_tabs && (c == '\n' || c == '\t'))
            || (code >= 0x20 && code != 0x7f && !(0x80..=0x9f).contains(&code))
        {
            out.push(c);
        }
    }
    out
}

fn non_empty_env_os_from<F>(name: &str, get_var: &mut F) -> Option<std::ffi::OsString>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    get_var(name).filter(|v| !v.to_string_lossy().trim().is_empty())
}

/// Resolves a home directory from an injected env reader with OS precedence.
pub fn resolve_home_dir_with<F>(
    mut get_var: F,
    windows_precedence: bool,
) -> Option<std::path::PathBuf>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    let home = if windows_precedence {
        non_empty_env_os_from("USERPROFILE", &mut get_var)
            .or_else(|| non_empty_env_os_from("HOME", &mut get_var))
            .or_else(|| {
                let drive = non_empty_env_os_from("HOMEDRIVE", &mut get_var)?;
                let path = non_empty_env_os_from("HOMEPATH", &mut get_var)?;
                let mut combined = drive;
                combined.push(path);
                Some(combined)
            })
    } else {
        non_empty_env_os_from("HOME", &mut get_var)
            .or_else(|| non_empty_env_os_from("USERPROFILE", &mut get_var))
    };
    home.map(std::path::PathBuf::from)
}

/// Resolves the current user's home directory using platform environment precedence
/// and ignoring unset or whitespace-only values.
pub fn user_home_dir() -> Option<std::path::PathBuf> {
    resolve_home_dir_with(|k| std::env::var_os(k), cfg!(windows))
}

/// Strips Windows verbatim path prefixes (`\\?\` and `\\?\UNC\`, plus forward-slash
/// `//?/` / `//?/UNC/` equivalents) while preserving the underlying drive or UNC path.
///
/// Maps `\\?\UNC\server\share` -> `\\server\share` and `\\?\C:\...` -> `C:\...`.
pub fn strip_windows_verbatim_prefix(path: &str) -> Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(r"unc\")) {
            return Cow::Owned(format!(r"\\{}", &rest[4..]));
        }
        if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("unc/")) {
            return Cow::Owned(format!(r"\\{}", &rest[4..]));
        }
        return Cow::Borrowed(rest);
    }
    if let Some(rest) = path.strip_prefix("//?/") {
        if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("unc/")) {
            return Cow::Owned(format!("//{}", &rest[4..]));
        }
        if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(r"unc\")) {
            return Cow::Owned(format!(r"\\{}", &rest[4..]));
        }
        return Cow::Borrowed(rest);
    }
    Cow::Borrowed(path)
}

/// Strips Windows verbatim `\\?\` / `\\?\UNC\` prefixes without changing case.
pub fn strip_win_verbatim_path(path: &std::path::Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        match strip_windows_verbatim_prefix(&raw) {
            Cow::Borrowed(b) if b.len() == raw.len() => path.to_path_buf(),
            stripped => std::path::PathBuf::from(stripped.as_ref()),
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

fn resolve_path_components_inner(
    anchored: &std::path::Path,
    depth: u8,
    fail_closed: bool,
    strip_verbatim: bool,
) -> Result<(std::path::PathBuf, bool), String> {
    use std::path::{Component, Path, PathBuf};

    const MAX_SYMLINK_HOPS: u8 = 40;
    let mut acc = PathBuf::new();
    let mut escaped_above_root = false;
    let comps: Vec<Component<'_>> = anchored.components().collect();

    for (idx, component) in comps.iter().enumerate() {
        match component {
            Component::Prefix(prefix) => {
                acc.push(prefix.as_os_str());
            }
            Component::RootDir => {
                acc.push(Component::RootDir);
                match std::fs::canonicalize(&acc) {
                    Ok(canon) => {
                        acc = if strip_verbatim {
                            strip_win_verbatim_path(&canon)
                        } else {
                            canon
                        };
                    }
                    Err(e) if fail_closed => {
                        return Err(format!("Failed to canonicalize '{}': {e}", acc.display()));
                    }
                    Err(_) => {}
                }
            }
            Component::CurDir => {}
            Component::Normal(seg) => {
                acc.push(seg);
                match std::fs::symlink_metadata(&acc) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if depth >= MAX_SYMLINK_HOPS {
                            return Err(format!(
                                "Too many levels of symbolic links resolving {}",
                                anchored.display()
                            ));
                        }
                        let raw_target = std::fs::read_link(&acc).map_err(|e| {
                            format!("Failed to read symbolic link {}: {e}", acc.display())
                        })?;
                        let mut next_path = if raw_target.is_absolute() {
                            raw_target
                        } else {
                            acc.parent().unwrap_or_else(|| Path::new("")).join(raw_target)
                        };
                        for rem in &comps[idx + 1..] {
                            next_path.push(rem.as_os_str());
                        }
                        let (resolved, sub_escaped) = resolve_path_components_inner(
                            &next_path,
                            depth + 1,
                            fail_closed,
                            strip_verbatim,
                        )?;
                        return Ok((resolved, escaped_above_root || sub_escaped));
                    }
                    Ok(_) => match std::fs::canonicalize(&acc) {
                        Ok(canon) => {
                            acc = if strip_verbatim {
                                strip_win_verbatim_path(&canon)
                            } else {
                                canon
                            };
                        }
                        Err(e) if fail_closed => {
                            return Err(format!("Failed to canonicalize '{}': {e}", acc.display()));
                        }
                        Err(_) => {}
                    },
                    Err(e) if fail_closed && e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(format!("Failed to inspect '{}': {e}", acc.display()));
                    }
                    Err(_) => {}
                }
            }
            Component::ParentDir => {
                if matches!(acc.components().next_back(), Some(Component::Normal(_))) {
                    acc.pop();
                } else {
                    escaped_above_root = true;
                    acc.push(Component::ParentDir);
                }
            }
        }
    }

    Ok((acc, escaped_above_root))
}

/// Resolves path components with 40-hop symlink traversal tracking and root-escape reporting.
pub fn resolve_path_components(
    anchored: &std::path::Path,
    fail_closed: bool,
    strip_verbatim: bool,
) -> Result<(std::path::PathBuf, bool), String> {
    resolve_path_components_inner(anchored, 0, fail_closed, strip_verbatim)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_surrogates_preserves_literal_escapes_and_strips_nul() {
        let input = "ok \\uD83D\\uDE48 bad \\uD83D tail \\uDC00 end \\\\uD800";
        let cleaned = sanitize_surrogates_cow(input);
        assert_eq!(cleaned, input);
        assert!(matches!(cleaned, Cow::Borrowed(_)));

        let input_with_nul = "Ti\u{1EBF}ng Vi\u{1EC7}t \u{1F648}\0";
        let cleaned_nul = sanitize_surrogates_cow(input_with_nul);
        assert_eq!(cleaned_nul, "Ti\u{1EBF}ng Vi\u{1EC7}t \u{1F648}");
    }

    #[test]
    fn sanitize_surrogates_handles_multibyte_utf8_near_escapes_without_panicking() {
        let input1 = "\\u123\u{1F600}";
        let cleaned1 = sanitize_surrogates_cow(input1);
        assert_eq!(cleaned1, "\\u123\u{1F600}");

        let input2 = "\\u\u{20AC}";
        let cleaned2 = sanitize_surrogates_cow(input2);
        assert_eq!(cleaned2, "\\u\u{20AC}");
    }

    #[test]
    fn split_and_strip_utf8_bom_handle_single_leading_bom() {
        assert_eq!(split_utf8_bom("\u{feff}hello"), ("\u{feff}", "hello"));
        assert_eq!(split_utf8_bom("hello"), ("", "hello"));
        assert_eq!(split_utf8_bom(""), ("", ""));
        assert_eq!(
            split_utf8_bom("\u{feff}\u{feff}hello"),
            ("\u{feff}", "\u{feff}hello")
        );
        assert_eq!(strip_utf8_bom("\u{feff}hello"), "hello");
        assert_eq!(strip_utf8_bom("hello"), "hello");
    }

    #[test]
    fn shared_utf8_and_char_truncation_never_splits_multibyte_chars() {
        let s = "ab\u{1F600}cd界ef";
        assert_eq!(floor_char_boundary(s, 3), 2);
        assert_eq!(floor_char_boundary(s, 6), 6);
        assert_eq!(truncate_head(s, 5, "..."), "ab...");
        assert_eq!(truncate_utf8_with_ellipsis(s.to_string(), 6), "ab...");
        assert_eq!(clip_utf8_prefix(s, 5), "ab");
        assert_eq!(clip_utf8_suffix(s, 4), "ef");
        assert_eq!(clip_utf8_suffix(s, 5), "界ef");
        assert_eq!(byte_index_at_char(s, 3), 6);
        assert_eq!(byte_index_at_char_from_end(s, 2), 11);
        assert_eq!(
            truncate_chars_with_suffix("ab\u{00E9}cd", 4, "...", false),
            "a..."
        );
        let mid = truncate_middle("alpha\n\u{1F600}middle\nomega", 10).unwrap();
        assert!(mid.contains("chars truncated"));
        assert!(mid.starts_with("Warning: truncated output"));
    }

    #[test]
    fn strip_ansi_control_and_bidi_handles_charset_c1_bidi_osc_and_cr() {
        let raw = concat!(
            "\x1b(B",
            "\x1b)0",
            "\x1b*A",
            "\x1b+B",
            "\x1b[31mred\x1b[0m",
            "\u{009B}32m",
            "\u{009D}osc\x07",
            "ok\x00\x08\x7f\u{0085}\u{202E}\u{2066}",
            "\tline1\r\nline2\rstep"
        );
        assert_eq!(
            strip_ansi_control_and_bidi(raw, true, false),
            "redok\tline1\nline2step"
        );
        assert_eq!(
            strip_ansi_control_and_bidi(raw, true, true),
            "redok\tline1\r\nline2\rstep"
        );
        assert_eq!(
            strip_ansi_control_and_bidi(raw, false, false),
            "redokline1line2step"
        );
        let bounded = format!("\x1b]0;{}TAIL", "x".repeat(MAX_ESCAPE_SEQ_CHARS + 50));
        assert!(strip_ansi_control_and_bidi(&bounded, true, true).ends_with("TAIL"));
    }

    #[test]
    fn resolve_home_dir_with_respects_platform_precedence_and_whitespace() {
        let env = |pairs: &[(&str, &str)]| {
            let map: std::collections::HashMap<String, std::ffi::OsString> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), std::ffi::OsString::from(v)))
                .collect();
            move |k: &str| map.get(k).cloned()
        };
        assert_eq!(
            resolve_home_dir_with(
                env(&[("HOME", "  "), ("USERPROFILE", "/u/profile")]),
                false
            ),
            Some(std::path::PathBuf::from("/u/profile"))
        );
        assert_eq!(
            resolve_home_dir_with(
                env(&[
                    ("USERPROFILE", ""),
                    ("HOME", ""),
                    ("HOMEDRIVE", "C:"),
                    ("HOMEPATH", "\\Users\\dev"),
                ]),
                true
            ),
            Some(std::path::PathBuf::from("C:\\Users\\dev"))
        );
        assert_eq!(
            resolve_home_dir_with(
                env(&[("HOMEDRIVE", "C:"), ("HOMEPATH", "   ")]),
                true
            ),
            None
        );
    }

    #[tokio::test]
    async fn user_home_dir_falls_back_to_home_when_userprofile_empty() {
        let lock = mehh_test_support::ENV_MUTEX.lock().await;
        let expected = std::env::temp_dir().join("mehh_home_fallback_test");
        let _guard = mehh_test_support::HomeGuard::enter(&expected, &lock);

        std::env::set_var("USERPROFILE", "");
        std::env::set_var("HOME", &expected);
        assert_eq!(user_home_dir().as_deref(), Some(expected.as_path()));

        std::env::set_var("HOME", "   ");
        assert_eq!(user_home_dir(), None);

        #[cfg(windows)]
        {
            std::env::set_var("HOMEDRIVE", "D:");
            std::env::set_var("HOMEPATH", r"\Users\Dev");
            assert_eq!(
                user_home_dir().as_deref(),
                Some(std::path::Path::new(r"D:\Users\Dev"))
            );
        }
        #[cfg(not(windows))]
        {
            std::env::set_var("USERPROFILE", expected.with_file_name("up_home"));
            std::env::set_var("HOME", &expected);
            assert_eq!(user_home_dir().as_deref(), Some(expected.as_path()));
        }
    }

    #[test]
    fn unicode_truncation_guards_short_caps_and_iso2022_designators() {
        let s = "ab\u{1F600}cd";
        assert_eq!(truncate_utf8_with_ellipsis(s.to_string(), 0), "");
        assert_eq!(truncate_utf8_with_ellipsis(s.to_string(), 1), "a");
        assert_eq!(truncate_utf8_with_ellipsis(s.to_string(), 2), "ab");
        assert_eq!(truncate_utf8_with_ellipsis(s.to_string(), 3), "...");
        assert!(truncate_utf8_with_ellipsis("éé".to_string(), 2).len() <= 2);

        assert_eq!(truncate_chars_with_suffix("abcdef", 0, "...", false), "");
        assert_eq!(truncate_chars_with_suffix("abcdef", 2, "...", false), "ab");
        assert_eq!(
            truncate_chars_with_suffix("ab\u{00E9}cd", 2, "...", true),
            "ab"
        );
        assert_eq!(truncate_chars_with_suffix("abcdef", 3, "...", false), "...");

        let raw = concat!("\x1b%G", "\x1b-A", "\x1b.A", "\x1b/A", "clean");
        assert_eq!(strip_ansi_control_and_bidi(raw, true, true), "clean");
    }

    #[test]
    fn resolve_path_components_fail_closed_propagates_canonicalize_error() {
        #[cfg(windows)]
        {
            let missing_drive = ('J'..='Z')
                .map(|letter| std::path::PathBuf::from(format!("{letter}:\\")))
                .find(|p| std::fs::canonicalize(p).is_err());
            if let Some(root) = missing_drive {
                let err = resolve_path_components(&root, true, true)
                    .expect_err("fail_closed must propagate RootDir canonicalize error");
                assert!(
                    err.contains("canonicalize"),
                    "unexpected error message: {err}"
                );
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir()
                .join(format!("mehh-unicode-fc-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let child = dir.join("child");
            std::fs::write(&child, b"x").unwrap();
            let mut perms = std::fs::metadata(&dir).unwrap().permissions();
            perms.set_mode(0o000);
            let _ = std::fs::set_permissions(&dir, perms);
            let res = if std::fs::symlink_metadata(&child).is_ok()
                && std::fs::canonicalize(&child).is_err()
            {
                Some(resolve_path_components(&child, true, true))
            } else {
                None
            };
            let mut restore = std::fs::metadata(&dir).unwrap().permissions();
            restore.set_mode(0o700);
            let _ = std::fs::set_permissions(&dir, restore);
            let _ = std::fs::remove_dir_all(&dir);
            if let Some(r) = res {
                assert!(r.is_err(), "fail_closed must propagate Normal canonicalize error");
            }
        }
        let target = std::env::temp_dir().join(format!(
            "mehh-unicode-fc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&target).unwrap();
        let ok = resolve_path_components(&target, true, true);
        let _ = std::fs::remove_dir_all(&target);
        assert!(ok.is_ok());
    }
}
