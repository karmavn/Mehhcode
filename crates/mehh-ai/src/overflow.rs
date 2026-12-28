//! Context window overflow detection across LLM providers.

use std::sync::LazyLock;

use regex::RegexSet;

use crate::types::{AssistantMessage, StopReason};

#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static OVERFLOW_PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)prompt is too long",
        r"(?i)input is too long for requested model",
        r"(?i)input length and max_tokens exceed context limit",
        r"(?i)exceeds the context window",
        r"(?i)input token count.*exceeds the maximum",
        r"(?i)maximum prompt length is \d+",
        r"(?i)reduce the length of the messages",
        r"(?i)maximum context length is \d+(?:\s+tokens)?",
        r"(?i)exceeds the limit of \d+\s*(?:tokens?|input tokens?|context)",
        r"(?i)exceeds the available context size",
        r"(?i)greater than the context length",
        r"(?i)context window exceeds limit",
        r"(?i)exceeded model token limit",
        r"(?i)too large for model with \d+ maximum context length",
        // Also covers "model_context_window_exceeded" as a substring.
        r"(?i)context[_ ]window[_ ]exceeded",
        r"(?i)context[_ ]length[_ ]exceeded",
        r"(?i)too many tokens",
        r"(?i)token limit exceeded",
        r"(?i)request_too_large",
        r"(?i)\b4(00|13)\b\s*(status code)?\s*\(no body\)",
    ])
    .expect("overflow regex set must compile")
});

#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static RATE_LIMIT_429_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)(?:\b(?:http|status)\s*:?\s*429\b|\b429\s+status\s+code\b|\berror\s+429\b)")
        .expect("429 rate-limit regex must compile")
});

#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static RATE_LIMIT_SHORT_TOKENS: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b(?:tpm|tpd|rpm|rpd|tps|itpm|otpm)\b")
        .expect("rate-limit regex must compile")
});

#[expect(clippy::expect_used, reason = "compile-time constant regex")]
static OUTPUT_LIMIT_PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)max_tokens exceeds the limit of",
        r"(?i)output token limit exceeded",
    ])
    .expect("output-limit regex set must compile")
});

fn is_rate_limit_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    RATE_LIMIT_429_PATTERN.is_match(&lower)
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("rate-limit")
        || lower.contains("ratelimit")
        || lower.contains("too many requests")
        || lower.contains("tokens per min")
        || lower.contains("requests per min")
        || lower.contains("tokens per sec")
        || lower.contains("requests per sec")
        || lower.contains("tokens per day")
        || lower.contains("requests per day")
        || RATE_LIMIT_SHORT_TOKENS.is_match(&lower)
        || lower.contains("quota exceeded")
        || lower.contains("insufficient_quota")
        || lower.contains("exceeded your current quota")
        || lower.contains("resource_exhausted")
}

/// Detects whether an `AssistantMessage` indicates the request exceeded the model's context window.
///
/// Covers explicit provider error payloads as well as silent token saturation (`StopReason::Stop` or
/// `StopReason::Length` when `usage` overflows `context_window`).
pub fn is_context_overflow(message: &AssistantMessage, context_window: u64) -> bool {
    if message.stop_reason == StopReason::ContextExceeded {
        return true;
    }

    if message.stop_reason == StopReason::Error {
        if let Some(err) = message.error_message.as_deref() {
            if !is_rate_limit_error(err)
                && !OUTPUT_LIMIT_PATTERNS.is_match(err)
                && OVERFLOW_PATTERNS.is_match(err)
            {
                return true;
            }
        }
    }

    if context_window > 0 && matches!(message.stop_reason, StopReason::Stop | StopReason::ToolUse) {
        let input_tokens = message
            .usage
            .input
            .saturating_add(message.usage.cache_read)
            .saturating_add(message.usage.cache_write);
        if input_tokens > context_window {
            return true;
        }
    }

    if context_window > 0 && message.stop_reason == StopReason::Length {
        let total = message
            .usage
            .input
            .saturating_add(message.usage.cache_read)
            .saturating_add(message.usage.cache_write)
            .saturating_add(message.usage.output);
        if total >= context_window {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{now_ms, Usage};

    fn err_msg(text: &str) -> AssistantMessage {
        AssistantMessage {
            content: Vec::new(),
            api: "test".to_string(),
            provider: "test".to_string(),
            model: "test-model".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            error_message: Some(text.to_string()),
            timestamp: now_ms(),
        }
    }

    #[test]
    fn test_provider_overflow_messages() {
        let cases = [
            "HTTP 400: prompt is too long: 205000 tokens > 200000 maximum",
            "HTTP 400: Your input exceeds the context window of this model",
            "HTTP 400: context_length_exceeded: maximum context length is 128000 tokens",
            "HTTP 400: Input token count of 1500000 exceeds the maximum number of tokens allowed",
            "HTTP 400: Input is too long for requested model",
            "HTTP 413: request_too_large",
            "HTTP 400: Prompt too many tokens for model",
            "HTTP 413: 413 status code (no body)",
            "HTTP 400: 400 (no body)",
            "HTTP 400: model_context_window_exceeded",
        ];

        for msg in cases {
            assert!(
                is_context_overflow(&err_msg(msg), 200_000),
                "Expected overflow match for: {msg}"
            );
        }
    }

    #[test]
    fn test_non_overflow_errors() {
        assert!(!is_context_overflow(
            &err_msg("HTTP 429: Rate limit exceeded"),
            200_000
        ));
        assert!(!is_context_overflow(
            &err_msg("HTTP 401: Invalid API key"),
            200_000
        ));
    }

    #[test]
    fn test_silent_usage_overflow() {
        let mut msg = AssistantMessage {
            content: Vec::new(),
            api: "test".to_string(),
            provider: "test".to_string(),
            model: "test".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: now_ms(),
        };
        msg.usage.input = 150_000;
        msg.usage.cache_read = 60_000;
        assert!(is_context_overflow(&msg, 200_000));

        msg.usage.input = 100_000;
        msg.usage.cache_read = 50_000;
        assert!(!is_context_overflow(&msg, 200_000));
    }

    #[test]
    fn test_silent_usage_overflow_includes_cache_write() {
        let mut msg = AssistantMessage {
            content: Vec::new(),
            api: "test".to_string(),
            provider: "test".to_string(),
            model: "test-model".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error_message: None,
            timestamp: now_ms(),
        };
        // input_tokens alone excludes cache writes; the real prompt is the sum.
        msg.usage.input = 10_000;
        msg.usage.cache_write = 195_000;
        msg.usage.cache_read = 0;
        assert!(
            is_context_overflow(&msg, 200_000),
            "Stop path must count cache_write tokens"
        );

        msg.stop_reason = StopReason::Length;
        msg.usage.input = 1_000;
        msg.usage.cache_write = 199_000;
        msg.usage.cache_read = 0;
        msg.usage.output = 2_000;
        assert!(
            is_context_overflow(&msg, 200_000),
            "Length path must count cache_write tokens"
        );
    }

    #[test]
    fn test_rate_limit_messages_do_not_trigger_context_overflow() {
        for err in [
            "HTTP 429: tokens per min (TPM) limit exceeded: Limit 30000, Requested 35000",
            "HTTP 429 Too Many Requests: Rate limit reached: too many tokens per min",
            "status 429 rate_limit_exceeded: request exceeds the limit of 100000 tokens per min",
        ] {
            let msg = err_msg(err);
            assert!(
                !is_context_overflow(&msg, 200_000),
                "rate-limit error falsely classified as context overflow: {err}"
            );
        }

        let tools_err = err_msg("BadRequest: tools list exceeds the limit of 128 tools");
        assert!(!is_context_overflow(&tools_err, 200_000));
        let tpd_err = err_msg("HTTP 429: tokens per day limit exceeded; exceeds the limit of 500000");
        assert!(!is_context_overflow(&tpd_err, 200_000));
        let trace_overflow = err_msg("HTTP 400: prompt is too long (trace: req_tpm_999 id_tpd123)");
        assert!(is_context_overflow(&trace_overflow, 200_000));
        let explicit_tpm = err_msg("HTTP 429: limit 10000 tpm exceeded the limit of 10000 tokens");
        assert!(!is_context_overflow(&explicit_tpm, 200_000));

        let mut ce_msg = err_msg("unrelated text");
        ce_msg.stop_reason = StopReason::ContextExceeded;
        assert!(is_context_overflow(&ce_msg, 0));

        assert!(is_context_overflow(
            &err_msg("HTTP 400: input length and max_tokens exceed context limit: 205000 > 200000"),
            200_000
        ));
        assert!(is_context_overflow(
            &err_msg("HTTP 400: This model's maximum context length is 32768."),
            32_768
        ));
        assert!(!is_context_overflow(
            &err_msg("HTTP 429: 100 rpm exceeded the limit of 100"),
            200_000
        ));

        let mut tool_use_msg = err_msg("");
        tool_use_msg.stop_reason = StopReason::ToolUse;
        tool_use_msg.usage.input = 205_000;
        assert!(is_context_overflow(&tool_use_msg, 200_000));
    }

    #[test]
    fn overflow_audit_fixes_429_output_limits_and_context_window_exceeded() {
        for msg in [
            "429 status code: token limit exceeded",
            "Error 429: too many tokens per second",
            "HTTP 400: max_tokens exceeds the limit of 8192 tokens",
            "HTTP 400: Output token limit exceeded",
        ] {
            assert!(
                !is_context_overflow(&err_msg(msg), 200_000),
                "expected false for: {msg}"
            );
        }
        for msg in [
            "HTTP 400: context_window_exceeded",
            "HTTP 400: context window exceeded",
        ] {
            assert!(
                is_context_overflow(&err_msg(msg), 200_000),
                "expected true for: {msg}"
            );
        }
    }
}
