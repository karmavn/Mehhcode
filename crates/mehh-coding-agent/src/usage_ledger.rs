//! Per-session provider-boundary usage accounting.
//!
//! Records terminal `AssistantMessage.usage` exactly once per `LlmProvider` call,
//! keeping raw providers untouched inside registries and `LeadWorkerManager`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mehh_ai::{
    AssistantEventStream, Context, ContextRef, LlmProvider, Model, StreamOptions, Usage,
};
use tokio_util::sync::CancellationToken;

/// Call site category for provider-boundary usage accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CallKind {
    Main,
    Worker,
    Subagent,
    Compaction,
    Auxiliary,
}

impl CallKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Worker => "worker",
            Self::Subagent => "subagent",
            Self::Compaction => "compaction",
            Self::Auxiliary => "auxiliary",
        }
    }
}

#[derive(Debug, Default)]
struct LedgerState {
    by_kind: BTreeMap<CallKind, Usage>,
    incomplete_calls: u64,
}

/// Shared per-trial usage ledger updated once per provider stream terminal event.
#[derive(Debug, Default)]
pub struct SessionUsageLedger {
    state: Mutex<LedgerState>,
    turns: AtomicU64,
    compactions: AtomicU64,
    repetition_loop_events: AtomicU64,
    semantic_loop_events: AtomicU64,
}

impl SessionUsageLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the start of a provider call; paired with [`Self::record_terminal`].
    pub fn begin_call(&self) {
        let mut st = mehh_ai::lock_recover(&self.state);
        st.incomplete_calls = st.incomplete_calls.saturating_add(1);
    }

    /// Adds terminal usage for `kind`. Only decrements `incomplete_calls` when
    /// the provider explicitly reported both input and output usage counts.
    pub fn record_terminal(&self, kind: CallKind, usage: &Usage, complete: bool) {
        let mut st = mehh_ai::lock_recover(&self.state);
        st.by_kind
            .entry(kind)
            .or_default()
            .saturating_add_assign(usage);
        if complete {
            st.incomplete_calls = st.incomplete_calls.saturating_sub(1);
        }
    }

    pub fn snapshot(&self) -> BTreeMap<CallKind, Usage> {
        mehh_ai::lock_recover(&self.state).by_kind.clone()
    }

    pub fn incomplete_calls(&self) -> u64 {
        mehh_ai::lock_recover(&self.state).incomplete_calls
    }

    pub fn record_turn(&self) {
        self.turns.fetch_add(1, Ordering::Relaxed);
    }

    pub fn turns(&self) -> u64 {
        self.turns.load(Ordering::Relaxed)
    }

    pub fn record_compaction(&self) {
        self.compactions.fetch_add(1, Ordering::Relaxed);
    }

    pub fn compactions(&self) -> u64 {
        self.compactions.load(Ordering::Relaxed)
    }

    pub fn record_repetition_loop_events(&self, count: u64) {
        if count > 0 {
            self.repetition_loop_events
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    pub fn repetition_loop_events(&self) -> u64 {
        self.repetition_loop_events.load(Ordering::Relaxed)
    }

    pub fn record_semantic_loop_events(&self, count: u64) {
        if count > 0 {
            self.semantic_loop_events.fetch_add(count, Ordering::Relaxed);
        }
    }

    pub fn semantic_loop_events(&self) -> u64 {
        self.semantic_loop_events.load(Ordering::Relaxed)
    }
}

/// Lightweight provider wrapper that observes terminal usage without altering
/// events, cloning contexts, or spawning relay tasks.
pub struct UsageMeterProvider {
    inner: Arc<dyn LlmProvider>,
    ledger: Arc<SessionUsageLedger>,
    kind: CallKind,
}

impl UsageMeterProvider {
    pub fn new(
        inner: Arc<dyn LlmProvider>,
        ledger: Arc<SessionUsageLedger>,
        kind: CallKind,
    ) -> Self {
        Self {
            inner,
            ledger,
            kind,
        }
    }

    fn attach(&self, stream: AssistantEventStream) -> AssistantEventStream {
        self.ledger.begin_call();
        let ledger = Arc::clone(&self.ledger);
        let kind = self.kind;
        stream.on_terminal(move |msg, complete| {
            ledger.record_terminal(kind, &msg.usage, complete);
        })
    }
}

impl LlmProvider for UsageMeterProvider {
    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> AssistantEventStream {
        let stream = self.inner.stream(model, context, options, cancel);
        self.attach(stream)
    }

    fn stream_borrowed(
        &self,
        model: &Model,
        context: ContextRef<'_>,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> AssistantEventStream {
        let stream = self.inner.stream_borrowed(model, context, options, cancel);
        self.attach(stream)
    }
}

/// Wraps `provider` with [`UsageMeterProvider`] only when a ledger is active.
pub(crate) fn maybe_meter_provider(
    provider: Arc<dyn LlmProvider>,
    ledger: Option<&Arc<SessionUsageLedger>>,
    kind: CallKind,
) -> Arc<dyn LlmProvider> {
    match ledger {
        Some(l) => Arc::new(UsageMeterProvider::new(provider, Arc::clone(l), kind)),
        None => provider,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_ai::{
        create_event_stream, sse::SseEvent, AssistantMessage, AssistantMessageEvent, StopReason,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[tokio::test]
    async fn dc_usage_missing_payload_ledger_counts() {
        struct ProviderCase {
            step: AtomicUsize,
        }
        impl LlmProvider for ProviderCase {
            fn stream(
                &self,
                model: &Model,
                _context: &Context,
                _options: &StreamOptions,
                _cancel: CancellationToken,
            ) -> AssistantEventStream {
                let idx = self.step.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = create_event_stream();
                match idx {
                    0 => {
                        // Anthropic Done missing usage
                        let mut st = mehh_ai::anthropic::AnthropicStreamState::new(model);
                        st.process_events(
                            &[
                                SseEvent {
                                    event: Some("message_start".into()),
                                    data: r#"{"message":{"id":"m1"}}"#.into(),
                                },
                                SseEvent {
                                    event: Some("message_stop".into()),
                                    data: "{}".into(),
                                },
                            ],
                            &tx,
                        );
                        st.finish(&tx);
                    }
                    1 => {
                        // OpenAI Error missing usage
                        let mut st = mehh_ai::openai::OpenAiStreamState::new(model);
                        st.mark_error("boom");
                        st.finish(&tx);
                    }
                    2 => {
                        // OpenAI Responses missing output_tokens
                        let mut st =
                            mehh_ai::openai_responses::OpenAiResponsesStreamState::new(model);
                        st.process_chunk(
                            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":5}}}"#,
                            &tx,
                        );
                        st.finish(&tx);
                    }
                    3 => {
                        // EOF without terminal
                        drop(tx);
                    }
                    4 => {
                        // Dropped before terminal
                        drop(tx);
                    }
                    _ => {
                        // Retry complete with 11 output tokens
                        let mut st = mehh_ai::anthropic::AnthropicStreamState::new(model);
                        st.process_events(
                            &[
                                SseEvent {
                                    event: Some("message_start".into()),
                                    data: r#"{"message":{"id":"m2","usage":{"input_tokens":4}}}"#
                                        .into(),
                                },
                                SseEvent {
                                    event: Some("message_delta".into()),
                                    data: r#"{"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":11}}"#
                                        .into(),
                                },
                                SseEvent {
                                    event: Some("message_stop".into()),
                                    data: "{}".into(),
                                },
                            ],
                            &tx,
                        );
                        st.finish(&tx);
                    }
                }
                rx
            }
        }

        let ledger = Arc::new(SessionUsageLedger::new());
        let metered: Arc<dyn LlmProvider> = Arc::new(UsageMeterProvider::new(
            Arc::new(ProviderCase {
                step: AtomicUsize::new(0),
            }),
            Arc::clone(&ledger),
            CallKind::Main,
        ));
        let model = mehh_ai::faux_model();
        let ctx = Context {
            system_prompt: None,
            messages: Vec::new(),
            tools: None,
        };
        let opts = StreamOptions::default();
        let cancel = CancellationToken::new();

        for i in 0..6 {
            let mut s = metered.stream(&model, &ctx, &opts, cancel.clone());
            if i == 4 {
                drop(s);
            } else {
                let _ = s.collect_final_message().await;
            }
        }
        let main = &ledger.snapshot()[&CallKind::Main];
        assert_eq!(ledger.incomplete_calls(), 5);
        assert_eq!(main.output, 11);

        // Explicit output 0 split across chunks => 0 incomplete
        let ledger2 = Arc::new(SessionUsageLedger::new());
        struct SplitZero;
        impl LlmProvider for SplitZero {
            fn stream(
                &self,
                model: &Model,
                _context: &Context,
                _options: &StreamOptions,
                _cancel: CancellationToken,
            ) -> AssistantEventStream {
                let (tx, rx) = create_event_stream();
                let mut st = mehh_ai::anthropic::AnthropicStreamState::new(model);
                st.process_events(
                    &[
                        SseEvent {
                            event: Some("message_start".into()),
                            data: r#"{"message":{"id":"mz","usage":{"input_tokens":7}}}"#.into(),
                        },
                        SseEvent {
                            event: Some("message_delta".into()),
                            data: r#"{"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}"#
                                .into(),
                        },
                        SseEvent {
                            event: Some("message_stop".into()),
                            data: "{}".into(),
                        },
                    ],
                    &tx,
                );
                st.finish(&tx);
                rx
            }
        }
        let metered2 = UsageMeterProvider::new(Arc::new(SplitZero), Arc::clone(&ledger2), CallKind::Main);
        let mut s = metered2.stream(&model, &ctx, &opts, cancel);
        let _ = s.collect_final_message().await.unwrap();
        assert_eq!(ledger2.incomplete_calls(), 0);
    }

    #[tokio::test]
    async fn dc_usage_meter_delegates_without_crossing_stream_methods() {
        struct StrictBorrowed {
            stream_called: AtomicBool,
            borrowed_called: AtomicBool,
        }
        impl LlmProvider for StrictBorrowed {
            fn stream(
                &self,
                model: &Model,
                _context: &Context,
                _options: &StreamOptions,
                _cancel: CancellationToken,
            ) -> AssistantEventStream {
                self.stream_called.store(true, Ordering::SeqCst);
                let (tx, rx) = create_event_stream();
                let _ = tx.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: AssistantMessage::empty_for_model(model),
                });
                rx
            }
            fn stream_borrowed(
                &self,
                model: &Model,
                _context: ContextRef<'_>,
                _options: &StreamOptions,
                _cancel: CancellationToken,
            ) -> AssistantEventStream {
                self.borrowed_called.store(true, Ordering::SeqCst);
                let (tx, rx) = create_event_stream();
                let _ = tx.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: AssistantMessage::empty_for_model(model),
                });
                rx
            }
        }
        let inner = Arc::new(StrictBorrowed {
            stream_called: AtomicBool::new(false),
            borrowed_called: AtomicBool::new(false),
        });
        let ledger = Arc::new(SessionUsageLedger::new());
        let metered = UsageMeterProvider::new(inner.clone(), ledger, CallKind::Main);
        let model = mehh_ai::faux_model();
        let ctx = Context {
            system_prompt: None,
            messages: Vec::new(),
            tools: None,
        };
        let mut s = metered.stream_borrowed(
            &model,
            ContextRef::from(&ctx),
            &StreamOptions::default(),
            CancellationToken::new(),
        );
        let _ = s.collect_final_message().await.unwrap();
        assert!(inner.borrowed_called.load(Ordering::SeqCst));
        assert!(!inner.stream_called.load(Ordering::SeqCst));
    }
}
