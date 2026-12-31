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

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CostSnapshot {
    pub known_usd: f64,
    pub unpriced_calls: u64,
    pub incomplete_calls: u64,
}

#[derive(Debug, Default)]
struct LedgerState {
    explicit_prices: Vec<Model>,
    unpriced_calls: u64,
    known_usd: f64,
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
        self.record_priced(kind, usage, complete, None);
    }

    pub fn set_prices(&self, registry: &crate::models_config::ModelRegistry) {
        let mut explicit_overrides: Vec<(String, String)> = Vec::new();
        let mut overridden_without_cost: Vec<(String, String, Model)> = Vec::new();
        let mut prices = Vec::new();
        for (provider, config) in registry.provider_configs() {
            for entry in &config.models {
                if let Some(mut model) = registry.resolve(provider, Some(&entry.id)) {
                    model.headers = None;
                    if entry.cost.is_some() {
                        explicit_overrides.push((
                            provider.to_ascii_lowercase(),
                            entry.id.to_ascii_lowercase(),
                        ));
                        prices.push(model);
                    } else {
                        overridden_without_cost.push((
                            provider.to_ascii_lowercase(),
                            entry.id.to_ascii_lowercase(),
                            model,
                        ));
                    }
                }
            }
        }
        for builtin in mehh_ai::builtin_models_slice() {
            let same_key = |p: &str, id: &str| {
                id.eq_ignore_ascii_case(&builtin.id)
                    && (p.eq_ignore_ascii_case(&builtin.provider)
                        || (is_openai_provider_alias(p)
                            && is_openai_provider_alias(&builtin.provider)))
            };
            if explicit_overrides.iter().any(|(p, id)| same_key(p, id)) {
                continue;
            }
            let matching_without_cost: Vec<_> = overridden_without_cost
                .iter()
                .filter(|(p, id, _)| same_key(p, id))
                .collect();
            if !matching_without_cost.is_empty() {
                for (_, _, resolved) in matching_without_cost {
                    let mut m = resolved.clone();
                    m.cost = builtin.cost.clone();
                    prices.push(m);
                }
                continue;
            }
            let mut m = builtin.clone();
            m.headers = None;
            prices.push(m);
        }
        mehh_ai::lock_recover(&self.state).explicit_prices = prices;
    }

    pub(crate) fn fresh_session(&self) -> Self {
        let prices = mehh_ai::lock_recover(&self.state).explicit_prices.clone();
        Self {
            state: Mutex::new(LedgerState {
                explicit_prices: prices,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn explicit_price(&self, model: &Model) -> bool {
        mehh_ai::lock_recover(&self.state)
            .explicit_prices
            .iter()
            .any(|m| {
                if !crate::models_config::same_http_endpoint(&m.base_url, &model.base_url)
                    || !m.id.eq_ignore_ascii_case(&model.id)
                    || !m.api.eq_ignore_ascii_case(&model.api)
                    || m.cost != model.cost
                {
                    return false;
                }
                m.provider.eq_ignore_ascii_case(&model.provider)
                    || (is_openai_provider_alias(&m.provider)
                        && is_openai_provider_alias(&model.provider))
            })
    }

    fn record_priced(
        &self,
        kind: CallKind,
        usage: &Usage,
        complete: bool,
        price: Option<&mehh_ai::ModelCost>,
    ) {
        let mut st = mehh_ai::lock_recover(&self.state);
        let valid_price = price.filter(|rate| rates_valid_for_usage(usage, rate));
        if let Some(rate) = valid_price {
            let mut measured = usage.clone();
            measured.calculate_cost(rate);
            mehh_ai::add_finite_cost(&mut st.known_usd, measured.cost.total);
            st.by_kind
                .entry(kind)
                .or_default()
                .saturating_add_assign(&measured);
        } else {
            st.unpriced_calls = st.unpriced_calls.saturating_add(1);
            let mut unpriced = usage.clone();
            unpriced.cost = mehh_ai::UsageCost::default();
            st.by_kind
                .entry(kind)
                .or_default()
                .saturating_add_assign(&unpriced);
        }
        if complete {
            st.incomplete_calls = st.incomplete_calls.saturating_sub(1);
        }
    }

    pub fn cost_snapshot(&self) -> CostSnapshot {
        let st = mehh_ai::lock_recover(&self.state);
        CostSnapshot { known_usd: st.known_usd, unpriced_calls: st.unpriced_calls, incomplete_calls: st.incomplete_calls }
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

    fn attach(&self, stream: AssistantEventStream, model: &Model) -> AssistantEventStream {
        self.ledger.begin_call();
        let price = model.cost.clone();
        let explicit = self.ledger.explicit_price(model);
        let ledger = Arc::clone(&self.ledger);
        let kind = self.kind;
        stream.on_terminal(move |msg, complete| {
            let u = &msg.usage;
            let rates = [(u.input, price.input), (u.output, price.output),
                (u.cache_read, price.cache_read), (u.cache_write, price.cache_write)];
            let priced = (explicit || rates.iter().any(|(_, r)| *r > 0.0))
                && rates.iter().all(|(tokens, r)| *tokens == 0 || (r.is_finite() && (*r > 0.0 || (explicit && *r == 0.0))));
            ledger.record_priced(kind, u, complete, priced.then_some(&price));
        })
    }
}

impl LlmProvider for UsageMeterProvider {
    fn provider_kind(&self) -> &'static str {
        self.inner.provider_kind()
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> AssistantEventStream {
        let stream = self.inner.stream(model, context, options, cancel);
        self.attach(stream, model)
    }

    fn stream_borrowed(
        &self,
        model: &Model,
        context: ContextRef<'_>,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> AssistantEventStream {
        let stream = self.inner.stream_borrowed(model, context, options, cancel);
        self.attach(stream, model)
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

fn is_openai_provider_alias(provider: &str) -> bool {
    provider.eq_ignore_ascii_case("openai") || provider.eq_ignore_ascii_case("openai-responses")
}

fn rates_valid_for_usage(usage: &Usage, rate: &mehh_ai::ModelCost) -> bool {
    [
        (usage.input, rate.input),
        (usage.output, rate.output),
        (usage.cache_read, rate.cache_read),
        (usage.cache_write, rate.cache_write),
    ]
    .iter()
    .all(|(tokens, r)| *tokens == 0 || (r.is_finite() && *r >= 0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mehh_ai::{
        create_event_stream, sse::SseEvent, AssistantMessage, AssistantMessageEvent, StopReason,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn ledger_cost_coverage_by_kind() {
        let ledger = SessionUsageLedger::new();
        let price = mehh_ai::ModelCost { input: 2., output: 8., cache_read: 0.5, cache_write: 3. };
        let usage = Usage { input: 1000, output: 100, cache_read: 400, cache_write: 100, ..Default::default() };
        ledger.begin_call();
        ledger.record_priced(CallKind::Worker, &usage, true, Some(&price));
        ledger.begin_call();
        ledger.record_priced(CallKind::Subagent, &usage, true, None);
        ledger.begin_call();
        ledger.record_priced(CallKind::Compaction, &usage, true, Some(&Default::default()));
        ledger.begin_call();
        let totals = ledger.cost_snapshot();
        assert!((totals.known_usd - 0.0033).abs() < 1e-9);
        assert_eq!((totals.unpriced_calls, totals.incomplete_calls), (1, 1));
    }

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

    #[tokio::test]
    async fn usage_meter_pricing_normalization_and_consistency() {
        struct FixedUsageProvider {
            kind: &'static str,
            usage: Usage,
        }
        impl LlmProvider for FixedUsageProvider {
            fn provider_kind(&self) -> &'static str {
                self.kind
            }
            fn stream(
                &self,
                model: &Model,
                _context: &Context,
                _options: &StreamOptions,
                _cancel: CancellationToken,
            ) -> AssistantEventStream {
                let (tx, rx) = create_event_stream();
                let mut msg = AssistantMessage::empty_for_model(model);
                msg.usage = self.usage.clone();
                let _ = tx.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: msg,
                });
                rx
            }
        }

        let dir = crate::TempTestDir::new("usage_ledger_pricing");
        let models_path = dir.path().join("models.json");
        std::fs::write(
            &models_path,
            serde_json::json!({
                "providers": {
                    "ep-a": {
                        "baseUrl": "https://a.example.invalid/v1",
                        "api": "openai-completions",
                        "models": [{
                            "id": "shared-id",
                            "contextWindow": 64000,
                            "maxTokens": 4096,
                            "cost": { "input": 1.0, "output": 2.0, "cacheRead": 0.5, "cacheWrite": 0.0 }
                        }]
                    },
                    "ep-b": {
                        "baseUrl": "https://b.example.invalid/v1",
                        "api": "openai-completions",
                        "models": [{
                            "id": "shared-id",
                            "contextWindow": 64000,
                            "maxTokens": 4096,
                            "cost": { "input": 5.0, "output": 10.0, "cacheRead": 0.0, "cacheWrite": 0.0 }
                        }]
                    },
                    "ep-no-cost": {
                        "baseUrl": "https://c.example.invalid/v1",
                        "api": "openai-completions",
                        "models": [{
                            "id": "unpriced-id",
                            "contextWindow": 64000,
                            "maxTokens": 4096
                        }]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let reg = crate::models_config::ModelRegistry::load_with_path(&models_path).unwrap();
        let ledger = Arc::new(SessionUsageLedger::new());
        ledger.set_prices(&reg);

        // provider_kind() delegates to inner provider.
        let inner = Arc::new(FixedUsageProvider {
            kind: "openai-responses",
            usage: Usage {
                input: 1_000_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                total_tokens: 1_000_000,
                ..Default::default()
            },
        });
        let metered = UsageMeterProvider::new(inner, Arc::clone(&ledger), CallKind::Main);
        assert_eq!(metered.provider_kind(), "openai-responses");

        let ctx = Context::default();
        let opts = StreamOptions::default();

        // Built-in `:free` catalog model is explicitly zero-cost (not unpriced).
        let free_model = reg
            .resolve("openrouter", Some("nvidia/nemotron-3-ultra-550b-a55b:free"))
            .unwrap();
        assert!(ledger.explicit_price(&free_model));
        let mut s = metered.stream(&free_model, &ctx, &opts, CancellationToken::new());
        let _ = s.collect_final_message().await.unwrap();
        assert_eq!(ledger.cost_snapshot().unpriced_calls, 0);

        // Trailing slash + uppercase host + openai-responses alias match built-in openai model.
        let mut alias_model = reg.resolve("openai-responses", Some("gpt-6.2-sol")).unwrap();
        alias_model.base_url = "https://API.OPENAI.COM/v1/".into();
        alias_model.id = "GPT-6.2-SOL".into();
        alias_model.provider = "OpenAI-Responses".into();
        alias_model.api = "OpenAI-Responses".into();
        assert!(ledger.explicit_price(&alias_model));
        // Different endpoint must NOT match the alias.
        let mut wrong_url = alias_model.clone();
        wrong_url.base_url = "https://other.example.invalid/v1/".into();
        assert!(!ledger.explicit_price(&wrong_url));

        // Duplicate model IDs across distinct endpoints keep distinct prices.
        let mut m_a = reg.resolve("ep-a", Some("shared-id")).unwrap();
        let m_b = reg.resolve("ep-b", Some("shared-id")).unwrap();
        assert!(ledger.explicit_price(&m_a));
        assert!(ledger.explicit_price(&m_b));
        m_a.cost = m_b.cost.clone();
        assert!(!ledger.explicit_price(&m_a));

        // Unpriced custom model (no cost in models.json) counts as unpriced.
        let unpriced = reg.resolve("ep-no-cost", Some("unpriced-id")).unwrap();
        assert!(!ledger.explicit_price(&unpriced));

        // Missing cache rate on cache hit counts as unpriced.
        let cache_usage = Usage {
            input: 100,
            output: 50,
            cache_read: 200,
            cache_write: 0,
            total_tokens: 350,
            ..Default::default()
        };
        let cache_provider = UsageMeterProvider::new(
            Arc::new(FixedUsageProvider {
                kind: "openai-completions",
                usage: cache_usage.clone(),
            }),
            Arc::clone(&ledger),
            CallKind::Worker,
        );
        let mut missing_cache_model = reg.resolve("ep-a", Some("shared-id")).unwrap();
        missing_cache_model.cost.cache_read = 0.0; // does not match explicit 0.5
        let mut s = cache_provider.stream(&missing_cache_model, &ctx, &opts, CancellationToken::new());
        let _ = s.collect_final_message().await.unwrap();
        assert_eq!(ledger.cost_snapshot().unpriced_calls, 1);

        // Invalid negative and NaN rates count as unpriced even if passed to record_priced.
        let bad_neg = mehh_ai::ModelCost {
            input: -1.0,
            output: 1.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        let bad_nan = mehh_ai::ModelCost {
            input: f64::NAN,
            output: 1.0,
            cache_read: 0.0,
            cache_write: 0.0,
        };
        ledger.begin_call();
        ledger.record_priced(CallKind::Auxiliary, &cache_usage, true, Some(&bad_neg));
        ledger.begin_call();
        ledger.record_priced(CallKind::Auxiliary, &cache_usage, true, Some(&bad_nan));
        assert_eq!(ledger.cost_snapshot().unpriced_calls, 3);

        // Valid priced call keeps known_usd == sum(by_kind.cost.total) and snapshots rate across price change.
        let turn_ledger = Arc::new(ledger.fresh_session());
        assert_eq!(turn_ledger.cost_snapshot().unpriced_calls, 0);
        assert!(turn_ledger.explicit_price(&m_b));
        let p_change = UsageMeterProvider::new(
            Arc::new(FixedUsageProvider {
                kind: "openai-completions",
                usage: Usage {
                    input: 1_000_000,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    total_tokens: 1_000_000,
                    ..Default::default()
                },
            }),
            Arc::clone(&turn_ledger),
            CallKind::Main,
        );
        let mut s1 = p_change.stream(&m_b, &ctx, &opts, CancellationToken::new());
        // Change registry prices after stream opened (before terminal event is drained).
        std::fs::write(
            &models_path,
            serde_json::json!({
                "providers": {
                    "ep-b": {
                        "baseUrl": "https://b.example.invalid/v1",
                        "api": "openai-completions",
                        "models": [{
                            "id": "shared-id",
                            "contextWindow": 64000,
                            "maxTokens": 4096,
                            "cost": { "input": 99.0, "output": 10.0, "cacheRead": 0.0, "cacheWrite": 0.0 }
                        }]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let reg2 = crate::models_config::ModelRegistry::load_with_path(&models_path).unwrap();
        turn_ledger.set_prices(&reg2);
        let _ = s1.collect_final_message().await.unwrap();
        let m_b2 = reg2.resolve("ep-b", Some("shared-id")).unwrap();
        let mut s2 = p_change.stream(&m_b2, &ctx, &opts, CancellationToken::new());
        let _ = s2.collect_final_message().await.unwrap();

        let snap = turn_ledger.cost_snapshot();
        let by_kind_sum: f64 = turn_ledger.snapshot().values().map(|u| u.cost.total).sum();
        assert!((snap.known_usd - 104.0).abs() < 1e-9, "got {}", snap.known_usd);
        assert!((snap.known_usd - by_kind_sum).abs() < 1e-12);
        assert_eq!(snap.unpriced_calls, 0);

        // stream_borrowed also meters with explicit price.
        let mut sb = p_change.stream_borrowed(
            &m_b2,
            ContextRef::from(&ctx),
            &opts,
            CancellationToken::new(),
        );
        let _ = sb.collect_final_message().await.unwrap();
        let snap2 = turn_ledger.cost_snapshot();
        let by_kind_sum2: f64 = turn_ledger.snapshot().values().map(|u| u.cost.total).sum();
        assert!((snap2.known_usd - 203.0).abs() < 1e-9);
        assert!((snap2.known_usd - by_kind_sum2).abs() < 1e-12);
    }
}
