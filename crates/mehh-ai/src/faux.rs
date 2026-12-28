use std::sync::{Arc, Mutex};
use crate::stream::{create_event_stream, AssistantEventStream, LlmProvider};
use crate::types::{
    now_ms, AssistantContentBlock, AssistantMessage, AssistantMessageEvent, Context, Model,
    ModelCost, ModelTier, StopReason, StreamOptions, TextContent, ToolCall, Usage,
};

pub type FauxHandler =
    Box<dyn Fn(&Model, &Context, &StreamOptions) -> AssistantMessage + Send + Sync>;

#[allow(clippy::large_enum_variant)]
pub enum FauxResponse {
    Message(AssistantMessage),
    Handler(FauxHandler),
}

#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub model: Model,
    pub context: Context,
    pub options: StreamOptions,
}

#[derive(Default)]
struct FauxState {
    responses: std::collections::VecDeque<FauxResponse>,
    requests: Vec<RecordedRequest>,
}

#[derive(Clone, Default)]
pub struct FauxProvider {
    inner: Arc<Mutex<FauxState>>,
}

impl FauxProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_responses(responses: Vec<AssistantMessage>) -> Self {
        let provider = Self::new();
        for resp in responses {
            provider.add_response(resp);
        }
        provider
    }

    pub fn add_response(&self, message: AssistantMessage) {
        let mut state = crate::lock_recover(&self.inner);
        state.responses.push_back(FauxResponse::Message(message));
    }

    pub fn add_handler(
        &self,
        handler: impl Fn(&Model, &Context, &StreamOptions) -> AssistantMessage + Send + Sync + 'static,
    ) {
        let mut state = crate::lock_recover(&self.inner);
        state.responses.push_back(FauxResponse::Handler(Box::new(handler)));
    }

    pub fn recorded_requests(&self) -> Vec<RecordedRequest> {
        let state = crate::lock_recover(&self.inner);
        state.requests.clone()
    }

    pub fn clear(&self) {
        let mut state = crate::lock_recover(&self.inner);
        state.responses.clear();
        state.requests.clear();
    }
}

impl LlmProvider for FauxProvider {
    fn provider_kind(&self) -> &'static str {
        "faux"
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: &StreamOptions,
        cancel: tokio_util::sync::CancellationToken,
    ) -> AssistantEventStream {
        let (sender, stream) = create_event_stream();

        let make_aborted = || {
            let mut aborted = AssistantMessage::empty_for_model(model);
            aborted.stop_reason = StopReason::Aborted;
            aborted.error_message = Some("Request was cancelled".to_string());
            aborted
        };

        if cancel.is_cancelled() {
            let message = make_aborted();
            let _ = sender.push(AssistantMessageEvent::Start {
                partial: message.clone(),
            });
            let _ = sender.push(AssistantMessageEvent::Error {
                reason: StopReason::Aborted,
                error: message,
            });
            return stream;
        }

        let response_opt = {
            let mut state = crate::lock_recover(&self.inner);
            state.requests.push(RecordedRequest {
                model: model.clone(),
                context: context.clone(),
                options: options.clone(),
            });
            state.responses.pop_front()
        };
        let message = match response_opt {
            Some(FauxResponse::Message(msg)) => msg,
            Some(FauxResponse::Handler(h)) => h(model, context, options),
            None => {
                let mut msg = faux_assistant_message("faux default response");
                msg.api = model.api.clone();
                msg.provider = model.provider.clone();
                msg.model = model.id.clone();
                msg
            }
        };

        if cancel.is_cancelled() {
            let aborted = make_aborted();
            let _ = sender.push(AssistantMessageEvent::Start {
                partial: aborted.clone(),
            });
            let _ = sender.push(AssistantMessageEvent::Error {
                reason: StopReason::Aborted,
                error: aborted,
            });
            return stream;
        }

        let mut partial = AssistantMessage {
            content: Vec::new(),
            api: message.api.clone(),
            provider: message.provider.clone(),
            model: message.model.clone(),
            response_id: message.response_id.clone(),
            usage: message.usage.clone(),
            stop_reason: message.stop_reason,
            error_message: message.error_message.clone(),
            timestamp: message.timestamp,
        };

        let mut events = Vec::with_capacity(message.content.len() * 3 + 2);
        events.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
        });

        for (index, block) in message.content.iter().enumerate() {
            match block {
                AssistantContentBlock::Text(t) => {
                    partial.content.push(AssistantContentBlock::Text(TextContent {
                        text: String::new(),
                        text_signature: t.text_signature.clone(),
                    }));
                    events.push(AssistantMessageEvent::TextStart {
                        content_index: index,
                        partial: partial.clone(),
                    });
                    if let Some(AssistantContentBlock::Text(slot)) = partial.content.get_mut(index) {
                        slot.text = t.text.clone();
                    }
                    events.push(AssistantMessageEvent::TextDelta {
                        content_index: index,
                        delta: t.text.clone(),
                        partial: partial.metadata_clone(),
                    });
                    events.push(AssistantMessageEvent::TextEnd {
                        content_index: index,
                        content: t.text.clone(),
                        partial: partial.clone(),
                    });
                }
                AssistantContentBlock::Thinking(th) => {
                    partial.content.push(AssistantContentBlock::Thinking(
                        crate::types::ThinkingContent {
                            thinking: String::new(),
                            thinking_signature: th.thinking_signature.clone(),
                            redacted: th.redacted,
                        },
                    ));
                    events.push(AssistantMessageEvent::ThinkingStart {
                        content_index: index,
                        partial: partial.clone(),
                    });
                    if let Some(AssistantContentBlock::Thinking(slot)) = partial.content.get_mut(index) {
                        slot.thinking = th.thinking.clone();
                    }
                    events.push(AssistantMessageEvent::ThinkingDelta {
                        content_index: index,
                        delta: th.thinking.clone(),
                        partial: partial.metadata_clone(),
                    });
                    events.push(AssistantMessageEvent::ThinkingEnd {
                        content_index: index,
                        content: th.thinking.clone(),
                        partial: partial.clone(),
                    });
                }
                AssistantContentBlock::ToolCall(tc) => {
                    partial.content.push(AssistantContentBlock::ToolCall(ToolCall {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        arguments: serde_json::Map::new(),
                        arguments_error: None,
                        thought_signature: tc.thought_signature.clone(),
                    }));
                    events.push(AssistantMessageEvent::ToolCallStart {
                        content_index: index,
                        partial: partial.clone(),
                    });
                    if let Some(AssistantContentBlock::ToolCall(slot)) = partial.content.get_mut(index) {
                        slot.arguments = tc.arguments.clone();
                        slot.arguments_error = tc.arguments_error.clone();
                    }
                    let delta = serde_json::to_string(&tc.arguments).unwrap_or_default();
                    events.push(AssistantMessageEvent::ToolCallDelta {
                        content_index: index,
                        delta,
                        partial: partial.metadata_clone(),
                    });
                    events.push(AssistantMessageEvent::ToolCallEnd {
                        content_index: index,
                        tool_call: tc.clone(),
                        partial: partial.clone(),
                    });
                }
            }
        }

        if message.stop_reason.is_terminal_failure() {
            events.push(AssistantMessageEvent::Error {
                reason: message.stop_reason,
                error: message,
            });
        } else {
            events.push(AssistantMessageEvent::Done {
                reason: message.stop_reason,
                message,
            });
        }

        sender.record_usage_presence(true, true);
        let mut saw_terminal = false;
        let mut iter = events.into_iter();
        while let Some(ev) = iter.next() {
            if cancel.is_cancelled() {
                if !saw_terminal {
                    // Retry while Full instead of dropping Error(Aborted):
                    // the consumer draining the channel will make room.
                    let mut aborted_ev = AssistantMessageEvent::Error {
                        reason: StopReason::Aborted,
                        error: make_aborted(),
                    };
                    let mut attempts = 0u32;
                    loop {
                        match sender.try_push(aborted_ev) {
                            Ok(()) => break,
                            Err(err) => match *err {
                                tokio::sync::mpsc::error::TrySendError::Full(ev) => {
                                    aborted_ev = ev;
                                    attempts += 1;
                                    if attempts > 250 {
                                        break;
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(2));
                                }
                                tokio::sync::mpsc::error::TrySendError::Closed(_) => break,
                            },
                        }
                    }
                }
                break;
            }
            let is_terminal = matches!(
                ev,
                AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
            );
            if let Err(err) = sender.try_push(ev) {
                if let tokio::sync::mpsc::error::TrySendError::Full(unsent) = *err {
                    let aborted_template = make_aborted();
                    let mut rest = Vec::with_capacity(iter.len() + 1);
                    rest.push(unsent);
                    rest.extend(iter);
                    let cancel_bg = cancel;
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            for pending in rest {
                                let pending_terminal = matches!(
                                    pending,
                                    AssistantMessageEvent::Done { .. }
                                        | AssistantMessageEvent::Error { .. }
                                );
                                tokio::select! {
                                    biased;
                                    _ = cancel_bg.cancelled() => {
                                        if !saw_terminal {
                                            // Channel is full by construction
                                            // (that is why we are on the bg
                                            // path); a try_push here would
                                            // silently drop the terminal
                                            // event. Await delivery instead
                                            // (fails promptly if closed).
                                            sender
                                                .send(AssistantMessageEvent::Error {
                                                    reason: StopReason::Aborted,
                                                    error: aborted_template,
                                                })
                                                .await;
                                        }
                                        break;
                                    }
                                    sent = sender.send(pending) => {
                                        if !sent {
                                            break;
                                        }
                                        if pending_terminal {
                                            saw_terminal = true;
                                        }
                                    }
                                }
                            }
                        });
                    } else {
                        std::thread::spawn(move || {
                            for pending in rest {
                                let pending_terminal = matches!(
                                    pending,
                                    AssistantMessageEvent::Done { .. }
                                        | AssistantMessageEvent::Error { .. }
                                );
                                let mut current = pending;
                                loop {
                                    if cancel_bg.is_cancelled() {
                                        if !saw_terminal {
                                            // Retry until delivered/closed:
                                            // a single try_push on the full
                                            // channel would drop Error(Aborted).
                                            let mut aborted_ev =
                                                AssistantMessageEvent::Error {
                                                    reason: StopReason::Aborted,
                                                    error: aborted_template,
                                                };
                                            let mut attempts = 0u32;
                                            loop {
                                                match sender.try_push(aborted_ev) {
                                                    Ok(()) => break,
                                                    Err(err) => match *err {
                                                        tokio::sync::mpsc::error::TrySendError::Full(ev) => {
                                                            aborted_ev = ev;
                                                            attempts += 1;
                                                            if attempts > 250 {
                                                                break;
                                                            }
                                                            std::thread::sleep(
                                                                std::time::Duration::from_millis(2),
                                                            );
                                                        }
                                                        tokio::sync::mpsc::error::TrySendError::Closed(_) => break,
                                                    },
                                                }
                                            }
                                        }
                                        return;
                                    }
                                    match sender.try_push(current) {
                                        Ok(()) => {
                                            if pending_terminal {
                                                saw_terminal = true;
                                            }
                                            break;
                                        }
                                        Err(err) => match *err {
                                            tokio::sync::mpsc::error::TrySendError::Full(ev) => {
                                                current = ev;
                                                std::thread::sleep(std::time::Duration::from_millis(2));
                                            }
                                            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                                                return;
                                            }
                                        },
                                    }
                                }
                            }
                        });
                    }
                }
                break;
            }
            if is_terminal {
                saw_terminal = true;
            }
        }

        stream
    }
}

pub fn faux_assistant_message(text: impl Into<String>) -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContentBlock::Text(TextContent {
            text: text.into(),
            text_signature: None,
        })],
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "faux-1".to_string(),
        response_id: Some("faux-resp".to_string()),
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        error_message: None,
        timestamp: now_ms(),
    }
}

pub fn faux_tool_call(
    id: impl Into<String>,
    name: impl Into<String>,
    args: serde_json::Value,
) -> ToolCall {
    let arguments = match args {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
        arguments_error: None,
        thought_signature: None,
    }
}

pub fn faux_tool_call_message(calls: Vec<ToolCall>) -> AssistantMessage {
    AssistantMessage {
        content: calls
            .into_iter()
            .map(AssistantContentBlock::ToolCall)
            .collect(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        model: "faux-1".to_string(),
        response_id: Some("faux-resp-tool".to_string()),
        usage: Usage::default(),
        stop_reason: StopReason::ToolUse,
        error_message: None,
        timestamp: now_ms(),
    }
}

pub fn faux_model() -> Model {
    Model {
        id: "faux-1".to_string(),
        name: "Faux Model".to_string(),
        api: "faux".to_string(),
        provider: "faux".to_string(),
        base_url: "http://localhost:0".to_string(),
        reasoning: true,
        input: vec!["text".to_string(), "image".to_string()],
        cost: ModelCost {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
        },
        context_window: 128_000,
        max_tokens: 4096,
        headers: None,
        ..Default::default()
    }
}

/// Faux model fixture explicitly tagged as [`ModelTier::Frontier`].
pub fn faux_frontier_model() -> Model {
    Model {
        id: "faux-frontier".to_string(),
        name: "Faux Frontier Model".to_string(),
        tier: Some(ModelTier::Frontier),
        ..faux_model()
    }
}

/// Faux model fixture explicitly tagged as [`ModelTier::Standard`].
pub fn faux_standard_model() -> Model {
    Model {
        id: "faux-standard".to_string(),
        name: "Faux Standard Model".to_string(),
        tier: Some(ModelTier::Standard),
        ..faux_model()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn test_faux_streaming_text() {
        let provider = FauxProvider::new();
        provider.add_response(faux_assistant_message("Hello from faux"));

        let model = faux_model();
        let context = Context::default();
        let options = StreamOptions::default();
        let cancel = CancellationToken::new();

        let mut stream = provider.stream(&model, &context, &options, cancel);
        let final_message = stream.collect_final_message().await.unwrap();

        assert_eq!(final_message.text_content(), "Hello from faux");
        assert_eq!(final_message.stop_reason, StopReason::Stop);

        let recorded = provider.recorded_requests();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].model.id, "faux-1");
    }

    #[test]
    fn dc_tier_registry() {
        assert_eq!(faux_model().tier, None);
        assert_eq!(faux_frontier_model().tier, Some(ModelTier::Frontier));
        assert_eq!(faux_standard_model().tier, Some(ModelTier::Standard));

        let legacy_json = serde_json::to_value(faux_model()).unwrap();
        assert!(legacy_json.get("tier").is_none());

        let frontier_json = serde_json::to_value(faux_frontier_model()).unwrap();
        assert_eq!(
            frontier_json.get("tier").and_then(|v| v.as_str()),
            Some("frontier")
        );
        let roundtrip: Model = serde_json::from_value(frontier_json).unwrap();
        assert_eq!(roundtrip.tier, Some(ModelTier::Frontier));

        let catalog = crate::catalog::builtin_models_slice();
        let tier_of = |id: &str| catalog.iter().find(|m| m.id == id).and_then(|m| m.tier);
        for id in [
            "claude-opus-5-5",
            "claude-fable-5-2",
            "gpt-6-astra",
            "gpt-6.2-astra",
        ] {
            assert_eq!(
                tier_of(id),
                Some(ModelTier::Frontier),
                "expected Frontier for {id}"
            );
        }
        for id in ["claude-sonnet-5-5", "gpt-6-sol"] {
            assert_eq!(
                tier_of(id),
                Some(ModelTier::Standard),
                "expected Standard for {id}"
            );
        }
        for id in [
            "deepseek/deepseek-v4.1-flash",
            "accounts/fireworks/models/deepseek-v4p1-flash",
        ] {
            assert_eq!(
                tier_of(id),
                Some(ModelTier::Compact),
                "expected Compact for {id}"
            );
        }
    }

    #[tokio::test]
    async fn test_faux_tool_call_stream() {
        let provider = FauxProvider::new();
        let call = faux_tool_call("c1", "bash", serde_json::json!({ "command": "ls" }));
        provider.add_response(faux_tool_call_message(vec![call]));

        let model = faux_model();
        let context = Context::default();
        let options = StreamOptions::default();
        let cancel = CancellationToken::new();

        let mut stream = provider.stream(&model, &context, &options, cancel);
        let final_message = stream.collect_final_message().await.unwrap();

        assert_eq!(final_message.stop_reason, StopReason::ToolUse);
        let calls = final_message.tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "bash");
        assert_eq!(
            calls[0].arguments.get("command"),
            Some(&serde_json::Value::String("ls".to_string()))
        );
    }

    #[tokio::test]
    async fn test_faux_handler() {
        let provider = FauxProvider::new();
        provider.add_handler(|model, _ctx, _opts| {
            faux_assistant_message(format!("Answer for model {}", model.id))
        });

        let model = faux_model();
        let context = Context::default();
        let options = StreamOptions::default();
        let cancel = CancellationToken::new();

        let mut stream = provider.stream(&model, &context, &options, cancel);
        let final_message = stream.collect_final_message().await.unwrap();

        assert_eq!(final_message.text_content(), "Answer for model faux-1");
    }

    #[tokio::test]
    async fn test_faux_pre_cancelled() {
        let provider = FauxProvider::new();
        let model = faux_model();
        let context = Context::default();
        let options = StreamOptions::default();
        let cancel = CancellationToken::new();
        cancel.cancel();

        let mut stream = provider.stream(&model, &context, &options, cancel);
        let final_message = stream.collect_final_message().await.unwrap();

        assert_eq!(final_message.stop_reason, StopReason::Aborted);
        assert_eq!(final_message.error_message.as_deref(), Some("Request was cancelled"));
    }

    #[tokio::test]
    async fn test_faux_handler_can_call_provider_without_deadlock() {
        let provider = std::sync::Arc::new(FauxProvider::new());
        let p_clone = std::sync::Arc::clone(&provider);
        provider.add_handler(move |_, _, _| {
            let count = p_clone.recorded_requests().len();
            faux_assistant_message(format!("requests={count}"))
        });

        let model = faux_model();
        let mut stream = provider.stream(
            &model,
            &Context::default(),
            &StreamOptions::default(),
            CancellationToken::new(),
        );
        let msg = stream.collect_final_message().await.unwrap();
        assert_eq!(msg.text_content(), "requests=1");
    }

    #[tokio::test]
    async fn faux_provider_emits_empty_block_on_start_events_and_overflows_full_channel_without_dropping() {
        let blocks: Vec<AssistantContentBlock> = (0..400)
            .map(|i| AssistantContentBlock::Text(TextContent {
                text: format!("block-{i}"),
                text_signature: None,
            }))
            .collect();
        let mut msg = faux_assistant_message("");
        msg.content = blocks;
        let provider = FauxProvider::with_responses(vec![msg]);
        let mut stream = provider.stream(
            &faux_model(),
            &Context::default(),
            &StreamOptions::default(),
            CancellationToken::new(),
        );
        let mut saw_text_start_empty = false;
        let mut done_seen = false;
        while let Some(ev) = stream.next().await {
            match ev {
                AssistantMessageEvent::TextStart { content_index: 0, partial } => {
                    if let Some(AssistantContentBlock::Text(t)) = partial.content.first() {
                        saw_text_start_empty = t.text.is_empty();
                    }
                }
                AssistantMessageEvent::Done { .. } => {
                    done_seen = true;
                }
                _ => {}
            }
        }
        assert!(saw_text_start_empty, "TextStart partial must contain empty placeholder text before TextDelta");
        assert!(done_seen, "400 blocks (>1024 events) must not drop trailing Done event");
    }

    #[tokio::test]
    async fn faux_provider_cancels_after_handler_and_sync_overflow_drain() {
        // 1. Handler cancelling token emits Error(Aborted) instead of Done
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let provider = FauxProvider::new();
        provider.add_handler(move |_m, _c, _o| {
            cancel_clone.cancel();
            faux_assistant_message("should be aborted")
        });
        let mut stream = provider.stream(
            &faux_model(),
            &Context::default(),
            &StreamOptions::default(),
            cancel,
        );
        let mut terminal = None;
        while let Some(ev) = stream.next().await {
            if matches!(ev, AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }) {
                assert!(terminal.is_none(), "must emit exactly one terminal event");
                terminal = Some(ev);
            }
        }
        assert!(
            matches!(
                terminal,
                Some(AssistantMessageEvent::Error {
                    reason: StopReason::Aborted,
                    ..
                })
            ),
            "expected Error(Aborted), got {terminal:?}"
        );

        // 2. Sync (no Tokio runtime) overflow drain stops promptly on cancel without leaking
        let blocks: Vec<AssistantContentBlock> = (0..450)
            .map(|i| {
                AssistantContentBlock::Text(TextContent {
                    text: format!("b-{i}"),
                    text_signature: None,
                })
            })
            .collect();
        let mut big = faux_assistant_message("");
        big.content = blocks;
        let sync_cancel = CancellationToken::new();
        let sync_cancel_bg = sync_cancel.clone();
        let join = std::thread::spawn(move || {
            let p = FauxProvider::with_responses(vec![big]);
            let s = p.stream(
                &faux_model(),
                &Context::default(),
                &StreamOptions::default(),
                sync_cancel_bg,
            );
            sync_cancel.cancel();
            drop(s);
        });
        join.join().expect("sync faux overflow thread must not panic");
    }
}
