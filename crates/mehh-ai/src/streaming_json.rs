//! JSON repair helper and tool call arguments streaming.

use serde_json::{Map, Value};

/// Repairs malformed JSON string literals by:
/// - escaping raw control characters inside strings
/// - doubling backslashes before invalid escape characters
pub fn repair_json(json: &str) -> String {
    let mut repaired = String::with_capacity(json.len());
    let mut in_string = false;
    let mut chars = json.char_indices().peekable();

    while let Some((_, ch)) = chars.next() {
        if !in_string {
            repaired.push(ch);
            if ch == '"' {
                in_string = true;
            }
            continue;
        }

        if ch == '"' {
            repaired.push(ch);
            in_string = false;
            continue;
        }

        if ch == '\\' {
            match chars.peek().copied() {
                None => {
                    repaired.push_str("\\\\");
                    continue;
                }
                Some((next_byte_idx, 'u')) => {
                    let remaining = &json[next_byte_idx..];
                    if remaining.len() >= 5
                        && remaining.as_bytes()[1..5].iter().all(|b| b.is_ascii_hexdigit())
                    {
                        repaired.push('\\');
                        repaired.push_str(&remaining[..5]);
                        for _ in 0..5 {
                            chars.next();
                        }
                        continue;
                    }
                    repaired.push_str("\\\\");
                    continue;
                }
                Some((_, next_ch))
                    if matches!(next_ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') =>
                {
                    repaired.push('\\');
                    repaired.push(next_ch);
                    chars.next();
                    continue;
                }
                Some(_) => {
                    repaired.push_str("\\\\");
                    continue;
                }
            }
        }

        if (ch as u32) <= 0x1f {
            match ch {
                '\x08' => repaired.push_str("\\b"),
                '\x0c' => repaired.push_str("\\f"),
                '\n' => repaired.push_str("\\n"),
                '\r' => repaired.push_str("\\r"),
                '\t' => repaired.push_str("\\t"),
                _ => {
                    use std::fmt::Write as _;
                    let _ = write!(&mut repaired, "\\u{:04x}", ch as u32);
                }
            }
        } else {
            repaired.push(ch);
        }
    }

    repaired
}

/// Parses the model's complete arguments text of a finished tool call.
/// Returns (arguments, arguments_error).
pub fn parse_tool_call_arguments(
    json: Option<&str>,
) -> (Map<String, Value>, Option<String>) {
    let Some(text) = json else {
        return (Map::new(), None);
    };
    if text.trim().is_empty() {
        return (Map::new(), None);
    }

    let parsed_val: Result<Value, _> = serde_json::from_str(text).or_else(|orig_err| {
        let repaired = repair_json(text);
        if repaired != text {
            serde_json::from_str(&repaired).map_err(|_| orig_err)
        } else {
            Err(orig_err)
        }
    });

    // Redact token-shaped/key-value secrets even with no caller-supplied
    // secret list (regex-based redaction), then enforce the hard cap on
    // the final snippet length.
    let snippet = crate::truncate_with_ellipsis(
        &crate::retry::redact_error_body_with_limit(
            text,
            &[],
            crate::retry::MAX_ERROR_BODY_CHARS,
        ),
        crate::retry::MAX_ERROR_BODY_CHARS,
    );

    match parsed_val {
        Ok(Value::Object(map)) => (map, None),
        Ok(_) => (
            Map::new(),
            Some(format!(
                "Tool arguments must be a JSON object\n\nReceived arguments:\n{snippet}"
            )),
        ),
        Err(err) => (
            Map::new(),
            Some(format!("{err}\n\nReceived arguments:\n{snippet}")),
        ),
    }
}

const MAX_TOOL_ARGS_BYTES: usize = 16 * 1024 * 1024;

/// Bounded deferred buffer for streaming tool call argument chunks.
///
/// Chunks are buffered verbatim and parsed once in [`Self::finish`].
#[derive(Debug)]
pub struct ToolCallArgumentsStream {
    text: String,
    overflowed: bool,
}

impl Default for ToolCallArgumentsStream {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolCallArgumentsStream {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            overflowed: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn has_overflowed(&self) -> bool {
        self.overflowed
    }

    pub fn push(&mut self, delta: &str) {
        if self.overflowed {
            return;
        }
        if self.text.len().saturating_add(delta.len()) > MAX_TOOL_ARGS_BYTES {
            self.overflowed = true;
            self.text = String::new();
            return;
        }
        self.text.push_str(delta);
    }

    pub fn replace(&mut self, text: &str) {
        // NOTE: replace intentionally resets `overflowed` when the snapshot
        // does not extend the buffered text: some providers restart the
        // arguments payload from scratch, and replace is the recovery path
        // (locked in by tool_call_arguments_stream_enforces_max_bytes_and_
        // resets_on_overwrite). Provider callers additionally guard with
        // has_overflowed() before replacing cumulative deltas.
        if !self.overflowed && text.starts_with(&self.text) {
            let delta = &text[self.text.len()..];
            if !delta.is_empty() {
                self.push(delta);
            }
        } else {
            self.text.clear();
            self.overflowed = false;
            self.push(text);
        }
    }

    pub fn finish(self) -> (Map<String, Value>, Option<String>) {
        if self.overflowed {
            return (
                Map::new(),
                Some(format!(
                    "Tool arguments exceeded maximum size of {MAX_TOOL_ARGS_BYTES} bytes"
                )),
            );
        }
        parse_tool_call_arguments(Some(&self.text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_json_fixes_raw_newlines_and_invalid_escapes() {
        // Raw newline and tab in string
        let raw = "{\"text\":\"line1\nline2\twith\x01ctrl\"}";
        let repaired = repair_json(raw);
        assert_eq!(repaired, "{\"text\":\"line1\\nline2\\twith\\u0001ctrl\"}");

        // Invalid escape \d and \url doubled without breaking valid \u0041
        let invalid = r#"{"num":"\d","link":"\url","valid":"\u0041"}"#;
        let repaired2 = repair_json(invalid);
        assert_eq!(
            repaired2,
            r#"{"num":"\\d","link":"\\url","valid":"\u0041"}"#
        );
    }

    #[test]
    fn parse_tool_call_arguments_rejects_non_object_with_ts_message() {
        let (args, err) = parse_tool_call_arguments(Some("[1,2]"));
        assert_eq!(args, Map::new());
        assert_eq!(
            err,
            Some("Tool arguments must be a JSON object\n\nReceived arguments:\n[1,2]".to_string())
        );
    }

    #[test]
    fn parse_tool_call_arguments_handles_empty_and_valid() {
        let (empty_args, empty_err) = parse_tool_call_arguments(None);
        assert_eq!(empty_args, Map::new());
        assert!(empty_err.is_none());

        let (empty_args2, empty_err2) = parse_tool_call_arguments(Some("   "));
        assert_eq!(empty_args2, Map::new());
        assert!(empty_err2.is_none());

        let (args, err) = parse_tool_call_arguments(Some(r#"{"key":"val\ue"}"#));
        assert!(err.is_none());
        assert_eq!(args.get("key").and_then(|v| v.as_str()), Some("val\\ue"));
    }

    #[test]
    fn parse_tool_call_arguments_reports_malformed_syntax() {
        let raw = r#"{"kind":"seek","time":.5}"#;
        let (args, err) = parse_tool_call_arguments(Some(raw));
        assert_eq!(args, Map::new());
        assert!(err.is_some());
        assert!(err.unwrap().ends_with(&format!("\n\nReceived arguments:\n{}", raw)));
    }

    #[test]
    fn tool_call_arguments_stream_pushes_chunks_and_parses_valid_json_at_finish() {
        let mut stream = ToolCallArgumentsStream::new();
        assert!(stream.text().is_empty());
        stream.push(r#"{"path":"src/"#);
        stream.push(r#"main.rs","line":"#);
        assert_eq!(stream.text(), r#"{"path":"src/main.rs","line":"#);
        stream.push("10}");

        let (args, err) = stream.finish();
        assert!(err.is_none());
        assert_eq!(args.get("path").and_then(|v| v.as_str()), Some("src/main.rs"));
        assert_eq!(args.get("line").and_then(|v| v.as_i64()), Some(10));
    }

    #[test]
    fn tool_call_arguments_stream_reports_malformed_json_at_finish() {
        let raw = r#"{"kind":"seek","time":.5}"#;
        let mut stream = ToolCallArgumentsStream::new();
        stream.push(raw);

        let (args, err) = stream.finish();
        assert!(args.is_empty());
        let err = err.expect("malformed JSON must report an argument error");
        assert!(err.ends_with(&format!("\n\nReceived arguments:\n{raw}")));
    }

    #[test]
    fn tool_call_arguments_stream_replace_extends_prefix_or_overwrites() {
        let mut stream = ToolCallArgumentsStream::new();
        stream.push(r#"{"a":"x"#);
        stream.replace(r#"{"a":"xyz"}"#);
        assert_eq!(stream.text(), r#"{"a":"xyz"}"#);
        let (args, err) = stream.finish();
        assert!(err.is_none());
        assert_eq!(args.get("a").and_then(|v| v.as_str()), Some("xyz"));

        let mut overwrite = ToolCallArgumentsStream::new();
        overwrite.push(r#"{"a":1}"#);
        overwrite.replace(r#"{"b":2}"#);
        assert_eq!(overwrite.text(), r#"{"b":2}"#);
        let (args, err) = overwrite.finish();
        assert!(err.is_none());
        assert_eq!(args.get("b").and_then(|v| v.as_i64()), Some(2));
        assert!(!args.contains_key("a"));
    }

    #[test]
    fn tool_call_arguments_stream_enforces_max_bytes_and_resets_on_overwrite() {
        let mut stream = ToolCallArgumentsStream::new();
        let one_mib = "z".repeat(1024 * 1024);
        for _ in 0..16 {
            stream.push(&one_mib);
        }
        assert_eq!(stream.text().len(), MAX_TOOL_ARGS_BYTES);
        stream.push("overflow");
        assert!(stream.has_overflowed());
        assert!(
            stream.text().is_empty(),
            "overflow must release the buffered text instead of retaining 16 MiB"
        );

        let (args, err) = stream.finish();
        assert!(args.is_empty());
        assert!(
            err.as_deref()
                .is_some_and(|e| e.contains("exceeded maximum size")),
            "expected overflow error, got {err:?}"
        );

        let mut reset_stream = ToolCallArgumentsStream::new();
        let over_limit = "q".repeat(MAX_TOOL_ARGS_BYTES + 1);
        reset_stream.push(&over_limit);
        assert!(reset_stream.text().is_empty());
        reset_stream.replace(r#"{"c":3"#);
        reset_stream.push("}");
        let (args, err) = reset_stream.finish();
        assert!(err.is_none());
        assert_eq!(args.get("c").and_then(|v| v.as_i64()), Some(3));
    }

    #[test]
    fn parse_tool_call_arguments_truncates_oversized_error_payloads() {
        let cap = crate::retry::MAX_ERROR_BODY_CHARS;
        let oversized_invalid = format!("{{\"bad\": \"{}\"", "a".repeat(cap + 500));
        let (_args1, err1) = parse_tool_call_arguments(Some(&oversized_invalid));
        let msg1 = err1.expect("invalid JSON must error");
        let tail1 = msg1.split("Received arguments:\n").nth(1).unwrap();
        assert!(
            tail1.chars().count() <= cap,
            "invalid JSON error payload not truncated: {} > {cap}",
            tail1.chars().count()
        );

        let oversized_non_obj = format!("[{}]", "1,".repeat(cap + 500).trim_end_matches(','));
        let (_args2, err2) = parse_tool_call_arguments(Some(&oversized_non_obj));
        let msg2 = err2.expect("non-object JSON must error");
        let tail2 = msg2.split("Received arguments:\n").nth(1).unwrap();
        assert!(
            tail2.chars().count() <= cap,
            "non-object JSON error payload not truncated: {} > {cap}",
            tail2.chars().count()
        );
    }
}
