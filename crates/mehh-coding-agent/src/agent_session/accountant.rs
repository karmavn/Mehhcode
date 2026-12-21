//! Incremental per-loop context token and usage accounting.
//!
//! Matches `crate::compaction::effective_context_tokens` while scanning only newly
//! appended suffix messages on steady-state turns.

use mehh_ai::Message;

use crate::compaction::estimate_message_tokens;

#[derive(Debug, Default)]
pub(crate) struct ContextAccountant {
    synced_len: usize,
    pub(crate) assistant_turns: usize,
    pub(crate) total_cost: f64,
    pub(crate) total_input: u64,
    pub(crate) total_cached: u64,
    pub(crate) total_output: u64,
    /// `(anchor_idx, prompt_used + estimate_message_tokens(messages[anchor_idx]))`
    anchor: Option<(usize, usize)>,
    tail_tokens_after_anchor: usize,
    unanchored_msg_tokens: usize,
    pub(crate) context_tokens: usize,
}

impl ContextAccountant {
    pub(crate) fn invalidate(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn sync(&mut self, messages: &[Message], overhead: usize) {
        if messages.len() < self.synced_len {
            self.invalidate();
        }
        let start = self.synced_len;
        for (offset, msg) in messages[start..].iter().enumerate() {
            let idx = start + offset;
            let est = estimate_message_tokens(msg);
            self.unanchored_msg_tokens = self.unanchored_msg_tokens.saturating_add(est);
            if let Message::Assistant(a) = msg {
                self.assistant_turns = self.assistant_turns.saturating_add(1);
                self.total_cost += a.usage.cost.total;
                self.total_input = self.total_input.saturating_add(a.usage.input);
                self.total_cached = self.total_cached.saturating_add(a.usage.cache_read);
                self.total_output = self.total_output.saturating_add(a.usage.output);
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
                        self.anchor = Some((idx, base));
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
            Some((_, base)) => base.saturating_add(self.tail_tokens_after_anchor),
            None => self.unanchored_msg_tokens.saturating_add(overhead),
        };
    }
}
