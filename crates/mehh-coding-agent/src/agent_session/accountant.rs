//! Incremental per-loop context token and usage accounting.
//!
//! Matches `crate::compaction::effective_context_tokens` while scanning only newly
//! appended suffix messages on steady-state turns.

use mehh_ai::Message;

use crate::compaction::estimate_message_tokens;

fn message_fingerprint(msg: &Message) -> u64 {
    use std::fmt::Write as _;
    use std::hash::Hasher;

    struct HashWriter<'a, H>(&'a mut H);
    impl<H: Hasher> std::fmt::Write for HashWriter<'_, H> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0.write(s.as_bytes());
            Ok(())
        }
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let _ = write!(HashWriter(&mut hasher), "{msg:?}");
    hasher.finish()
}

#[derive(Debug, Default)]
pub(crate) struct ContextAccountant {
    synced_len: usize,
    pub(crate) assistant_turns: usize,
    pub(crate) total_cost: f64,
    pub(crate) total_cached: u64,
    /// `(anchor_idx, prompt_used + estimate_message_tokens(msg), fingerprint)`
    /// The fingerprint guards against in-place mutation of the anchor
    /// message that bypasses `record_replacement`.
    anchor: Option<(usize, usize, u64)>,
    tail_tokens_after_anchor: usize,
    unanchored_msg_tokens: usize,
    pub(crate) context_tokens: usize,
}

impl ContextAccountant {
    pub(crate) fn invalidate(&mut self) {
        *self = Self::default();
    }

    /// Updates cached estimates when `prepare_request` replaces an already-synced
    /// message (typically the trailing message after attaching meter/MOIM blocks).
    pub(crate) fn record_replacement(
        &mut self,
        idx: usize,
        old_msg: &Message,
        new_msg: &Message,
        overhead: usize,
    ) {
        if idx >= self.synced_len {
            return;
        }
        if self.anchor.is_some_and(|(a_idx, ..)| a_idx == idx) {
            self.invalidate();
            return;
        }
        let old_est = estimate_message_tokens(old_msg);
        let new_est = estimate_message_tokens(new_msg);
        self.unanchored_msg_tokens = self
            .unanchored_msg_tokens
            .saturating_sub(old_est)
            .saturating_add(new_est);
        if self.anchor.is_some_and(|(a_idx, ..)| idx > a_idx) {
            self.tail_tokens_after_anchor = self
                .tail_tokens_after_anchor
                .saturating_sub(old_est)
                .saturating_add(new_est);
        }
        self.context_tokens = match self.anchor {
            Some((_, base, _)) => base.saturating_add(self.tail_tokens_after_anchor),
            None => self.unanchored_msg_tokens.saturating_add(overhead),
        };
    }

    pub(crate) fn sync(&mut self, messages: &[Message], overhead: usize) {
        if messages.len() < self.synced_len {
            self.invalidate();
        }
        if let Some((anchor_idx, _base, fingerprint)) = self.anchor {
            let stale = messages
                .get(anchor_idx)
                .is_none_or(|m| message_fingerprint(m) != fingerprint);
            if stale {
                self.invalidate();
            }
        }
        let start = self.synced_len;
        for (offset, msg) in messages[start..].iter().enumerate() {
            let idx = start + offset;
            let est = estimate_message_tokens(msg);
            self.unanchored_msg_tokens = self.unanchored_msg_tokens.saturating_add(est);
            if let Message::Assistant(a) = msg {
                self.assistant_turns = self.assistant_turns.saturating_add(1);
                // Usage costs should already be sanitized upstream, but guard
                // against NaN/negative poison values corrupting the total.
                if a.usage.cost.total.is_finite() && a.usage.cost.total >= 0.0 {
                    self.total_cost += a.usage.cost.total;
                }
                self.total_cached = self.total_cached.saturating_add(a.usage.cache_read);
                if !a.stop_reason.is_terminal_failure() {
                    let prompt_used = a
                        .usage
                        .input
                        .saturating_add(a.usage.cache_read)
                        .saturating_add(a.usage.cache_write);
                    if prompt_used > 0 {
                        let base = usize::try_from(prompt_used)
                            .unwrap_or(usize::MAX)
                            .saturating_add(est);
                        self.anchor = Some((idx, base, message_fingerprint(msg)));
                        self.tail_tokens_after_anchor = 0;
                        continue;
                    }
                }
            }
            if self.anchor.is_some() {
                self.tail_tokens_after_anchor = self.tail_tokens_after_anchor.saturating_add(est);
            }
        }
        self.synced_len = messages.len();
        self.context_tokens = match self.anchor {
            Some((_, base, _)) => base.saturating_add(self.tail_tokens_after_anchor),
            None => self.unanchored_msg_tokens.saturating_add(overhead),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::effective_context_tokens;
    use mehh_ai::{
        AssistantContentBlock, AssistantMessage, StopReason, TextContent, ToolResultContentBlock,
        ToolResultMessage, Usage, UserContent, UserMessage,
    };

    #[test]
    fn dc_accountant_record_replacement_matches_effective_tokens() {
        let overhead = 500;
        let user = Message::User(UserMessage {
            content: UserContent::Text("hello".into()),
            timestamp: 1,
        });
        let mut assistant = AssistantMessage {
            content: vec![AssistantContentBlock::Text(TextContent {
                text: "checking".into(),
                text_signature: None,
            })],
            api: "openai".into(),
            provider: "openai".into(),
            model: "test".into(),
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            error_message: None,
            timestamp: 2,
            response_id: None,
        };
        assistant.usage.input = 1000;
        let tr_orig = Message::ToolResult(ToolResultMessage {
            tool_call_id: "tc1".into(),
            tool_name: "read".into(),
            content: vec![ToolResultContentBlock::Text(TextContent {
                text: "ok".into(),
                text_signature: None,
            })],
            details: None,
            is_error: false,
            timestamp: 3,
            duration_ms: None,
            usage: None,
        });
        let mut tr_replaced = tr_orig.clone();
        if let Message::ToolResult(ref mut tr) = tr_replaced {
            tr.content.push(ToolResultContentBlock::Text(TextContent {
                text: "[meter: turn 1/10 | ctx 1%]\n".repeat(40),
                text_signature: None,
            }));
        }

        let mut msgs = vec![user, Message::Assistant(assistant), tr_orig.clone()];
        let mut acct = ContextAccountant::default();
        acct.sync(&msgs, overhead);
        assert_eq!(acct.context_tokens, effective_context_tokens(&msgs, overhead));

        acct.record_replacement(2, &tr_orig, &tr_replaced, overhead);
        msgs[2] = tr_replaced;
        assert_eq!(acct.context_tokens, effective_context_tokens(&msgs, overhead));

        // Next sync on unchanged length must preserve parity.
        acct.sync(&msgs, overhead);
        assert_eq!(acct.context_tokens, effective_context_tokens(&msgs, overhead));
    }

    #[test]
    fn dc_wave3_accountant_anchor_fingerprint_detects_mutation() {
        let overhead = 500;
        let user = Message::User(UserMessage {
            content: UserContent::Text("hello".into()),
            timestamp: 1,
        });
        let mut assistant = AssistantMessage {
            content: vec![AssistantContentBlock::Text(TextContent {
                text: "checking".into(),
                text_signature: None,
            })],
            api: "openai".into(),
            provider: "openai".into(),
            model: "test".into(),
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            error_message: None,
            timestamp: 2,
            response_id: None,
        };
        assistant.usage.input = 1000;
        let mut msgs = vec![user, Message::Assistant(assistant)];
        let mut acct = ContextAccountant::default();
        acct.sync(&msgs, overhead);
        assert_eq!(acct.context_tokens, effective_context_tokens(&msgs, overhead));

        // Mutate the anchor assistant in place (same length, no
        // record_replacement call): sync must detect the fingerprint
        // mismatch and rescan instead of reusing the stale anchor base.
        if let Message::Assistant(a) = &mut msgs[1] {
            a.content = vec![AssistantContentBlock::Text(TextContent {
                text: "checking with a much longer replacement body".into(),
                text_signature: None,
            })];
        }
        acct.sync(&msgs, overhead);
        assert_eq!(
            acct.context_tokens,
            effective_context_tokens(&msgs, overhead),
            "anchor mutation without record_replacement must resync"
        );
    }
}
