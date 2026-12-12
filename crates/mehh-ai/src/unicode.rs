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
}
