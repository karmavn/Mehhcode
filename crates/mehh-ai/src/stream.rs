use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use crate::types::{
    AssistantMessage, AssistantMessageEvent, Context, ContextRef, Model, StopReason, StreamOptions,
};
use anyhow::{anyhow, Result};
use tokio::sync::mpsc::{channel, Receiver, Sender};

const USAGE_HAS_INPUT: u8 = 1;
const USAGE_HAS_OUTPUT: u8 = 2;

#[derive(Debug, Default)]
struct UsagePresence {
    flags: AtomicU8,
}

impl UsagePresence {
    fn record(&self, has_input: bool, has_output: bool) {
        let mut bits = 0u8;
        if has_input {
            bits |= USAGE_HAS_INPUT;
        }
        if has_output {
            bits |= USAGE_HAS_OUTPUT;
        }
        if bits != 0 {
            self.flags.fetch_or(bits, Ordering::Release);
        }
    }

    fn is_complete(&self) -> bool {
        self.flags.load(Ordering::Acquire) == (USAGE_HAS_INPUT | USAGE_HAS_OUTPUT)
    }
}

type TerminalCallback = Box<dyn FnOnce(&AssistantMessage, bool) + Send + 'static>;

pub(crate) fn redact_stream_error(secrets: &[String], msg: &str) -> String {
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    crate::retry::redact_error_body_with_limit(msg, &refs, crate::retry::MAX_ERROR_BODY_CHARS)
}

pub(crate) fn mark_stream_status(
    output: &mut AssistantMessage,
    secrets: &[String],
    reason: StopReason,
    msg: &str,
) {
    output.stop_reason = reason;
    output.error_message = Some(redact_stream_error(secrets, msg));
}

const EVENT_CHANNEL_CAPACITY: usize = 1024;

#[derive(Clone, Debug)]
pub struct AssistantEventSender {
    sender: Sender<AssistantMessageEvent>,
    usage_presence: Arc<UsagePresence>,
}

impl AssistantEventSender {
    pub(crate) fn record_usage_presence(&self, has_input: bool, has_output: bool) {
        self.usage_presence.record(has_input, has_output);
    }

    pub fn push(&self, event: AssistantMessageEvent) -> bool {
        self.sender.try_send(event).is_ok()
    }

    pub fn try_push(
        &self,
        event: AssistantMessageEvent,
    ) -> Result<(), Box<tokio::sync::mpsc::error::TrySendError<AssistantMessageEvent>>> {
        self.sender.try_send(event).map_err(Box::new)
    }

    pub async fn send(&self, event: AssistantMessageEvent) -> bool {
        self.sender.send(event).await.is_ok()
    }

    /// Drains and sends all queued events while retaining `events`'s backing allocation.
    /// Test-only: runtime drives use `send_drain_cancellable`.
    #[cfg(test)]
    pub(crate) async fn send_drain(&self, events: &mut Vec<AssistantMessageEvent>) -> bool {
        for event in events.drain(..) {
            if self.sender.send(event).await.is_err() {
                return false;
            }
        }
        true
    }

    pub(crate) async fn closed(&self) {
        self.sender.closed().await;
    }

    /// Drains queued events via `try_send` first, only racing `cancel.cancelled()` when full
    /// so an already-cancelled token still delivers `Error(Aborted)` on a non-full channel.
    pub(crate) async fn send_drain_cancellable(
        &self,
        events: &mut Vec<AssistantMessageEvent>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> bool {
        for event in events.drain(..) {
            match self.sender.try_send(event) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return false,
                Err(tokio::sync::mpsc::error::TrySendError::Full(ev)) => {
                    let is_terminal = matches!(
                        ev,
                        AssistantMessageEvent::Done { .. }
                            | AssistantMessageEvent::Error { .. }
                    );
                    if cancel.is_cancelled() {
                        if is_terminal {
                            // Cancel still preempts a blocked drain (the
                            // consumer synthesizes its own Aborted fallback
                            // when the stream closes); do not hang forever
                            // waiting for a slot. Non-terminal events are
                            // dropped so a later terminal event can still
                            // take a slot freed in the meantime.
                            return false;
                        }
                        continue;
                    }
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            if is_terminal {
                                return false;
                            }
                            continue;
                        }
                        res = self.sender.send(ev) => {
                            if res.is_err() {
                                return false;
                            }
                        }
                    }
                }
            }
        }
        true
    }
}

pub struct AssistantEventStream {
    receiver: Receiver<AssistantMessageEvent>,
    usage_presence: Arc<UsagePresence>,
    on_terminal: Option<TerminalCallback>,
}

impl AssistantEventStream {
    /// Registers a one-shot observer invoked when the stream yields its first terminal
    /// (`Done` or `Error`) event. The `bool` argument is `true` only when the provider
    /// explicitly reported both input and output usage counts (including `0`).
    pub fn on_terminal(
        mut self,
        f: impl FnOnce(&AssistantMessage, bool) + Send + 'static,
    ) -> Self {
        self.on_terminal = Some(match self.on_terminal.take() {
            Some(prev) => Box::new(move |msg, complete| {
                prev(msg, complete);
                f(msg, complete);
            }),
            None => Box::new(f),
        });
        self
    }

    pub async fn next(&mut self) -> Option<AssistantMessageEvent> {
        let ev = self.receiver.recv().await?;
        match &ev {
            AssistantMessageEvent::Done { message, .. } => {
                if let Some(cb) = self.on_terminal.take() {
                    cb(message, self.usage_presence.is_complete());
                }
            }
            AssistantMessageEvent::Error { error, .. } => {
                if let Some(cb) = self.on_terminal.take() {
                    cb(error, self.usage_presence.is_complete());
                }
            }
            _ => {}
        }
        Some(ev)
    }

    pub async fn collect_final_message(&mut self) -> Result<AssistantMessage> {
        while let Some(event) = self.next().await {
            match event {
                AssistantMessageEvent::Done { message, .. } => {
                    return Ok(message);
                }
                AssistantMessageEvent::Error { error, .. } => {
                    return Ok(error);
                }
                AssistantMessageEvent::Start { .. }
                | AssistantMessageEvent::TextStart { .. }
                | AssistantMessageEvent::TextDelta { .. }
                | AssistantMessageEvent::TextEnd { .. }
                | AssistantMessageEvent::ThinkingStart { .. }
                | AssistantMessageEvent::ThinkingDelta { .. }
                | AssistantMessageEvent::ThinkingEnd { .. }
                | AssistantMessageEvent::ToolCallStart { .. }
                | AssistantMessageEvent::ToolCallDelta { .. }
                | AssistantMessageEvent::ToolCallEnd { .. } => {}
            }
        }
        Err(anyhow!("Stream closed without final Done or Error event"))
    }
}

pub fn create_event_stream() -> (AssistantEventSender, AssistantEventStream) {
    create_event_stream_with_capacity(EVENT_CHANNEL_CAPACITY)
}

pub fn create_event_stream_with_capacity(
    capacity: usize,
) -> (AssistantEventSender, AssistantEventStream) {
    let (sender, receiver) = channel(capacity.max(1));
    let usage_presence = Arc::new(UsagePresence::default());
    (
        AssistantEventSender {
            sender,
            usage_presence: Arc::clone(&usage_presence),
        },
        AssistantEventStream {
            receiver,
            usage_presence,
            on_terminal: None,
        },
    )
}

pub trait LlmProvider: Send + Sync {
    /// Short stable identifier of the provider implementation (e.g. `"anthropic"`, `"openai-responses"`).
    fn provider_kind(&self) -> &'static str {
        "custom"
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: &StreamOptions,
        cancel: tokio_util::sync::CancellationToken,
    ) -> AssistantEventStream;

    fn stream_borrowed(
        &self,
        model: &Model,
        context: ContextRef<'_>,
        options: &StreamOptions,
        cancel: tokio_util::sync::CancellationToken,
    ) -> AssistantEventStream {
        self.stream(model, &context.to_owned_context(), options, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{now_ms, StopReason, Usage};

    #[tokio::test]
    async fn test_stream_push_and_collect_done() {
        let (sender, mut stream) = create_event_stream();

        let message = AssistantMessage {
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

        assert!(sender.push(AssistantMessageEvent::Start {
            partial: message.clone(),
        }));
        assert!(sender.push(AssistantMessageEvent::Done {
            reason: StopReason::Stop,
            message: message.clone(),
        }));

        let final_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(final_msg.model, "test-model");
        assert_eq!(final_msg.stop_reason, StopReason::Stop);
    }

    #[tokio::test]
    async fn test_stream_collect_error() {
        let (sender, mut stream) = create_event_stream();

        let error_msg = AssistantMessage {
            content: Vec::new(),
            api: "test".to_string(),
            provider: "test".to_string(),
            model: "test-model".to_string(),
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            error_message: Some("rate limited".to_string()),
            timestamp: now_ms(),
        };

        assert!(sender.push(AssistantMessageEvent::Error {
            reason: StopReason::Error,
            error: error_msg.clone(),
        }));

        let final_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(final_msg.stop_reason, StopReason::Error);
        assert_eq!(final_msg.error_message.as_deref(), Some("rate limited"));
    }

    #[tokio::test]
    async fn test_stream_truncation_without_terminal_event_errors() {
        let (sender, mut stream) = create_event_stream();
        let partial = AssistantMessage::empty_for_model(&crate::faux::faux_model());
        assert!(sender.push(AssistantMessageEvent::Start { partial }));
        drop(sender);
        let err = stream.collect_final_message().await.unwrap_err();
        assert!(err.to_string().contains("without final Done or Error"));
    }

    #[tokio::test]
    async fn test_stream_try_push_reports_closed_and_full() {
        let (sender, stream) = create_event_stream();
        let partial = AssistantMessage::empty_for_model(&crate::faux::faux_model());

        assert!(sender
            .try_push(AssistantMessageEvent::Start {
                partial: partial.clone(),
            })
            .is_ok());

        for _ in 1..EVENT_CHANNEL_CAPACITY {
            assert!(sender
                .try_push(AssistantMessageEvent::Start {
                    partial: partial.clone(),
                })
                .is_ok());
        }

        assert!(matches!(
            sender
                .try_push(AssistantMessageEvent::Start {
                    partial: partial.clone(),
                })
                .map_err(|e| *e),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_))
        ));
        assert!(!sender.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
        }));

        drop(stream);
        assert!(matches!(
            sender
                .try_push(AssistantMessageEvent::Start { partial })
                .map_err(|e| *e),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
        ));
    }

    #[tokio::test]
    async fn test_stream_send_drain_preserves_capacity_and_handles_closed_receiver() {
        let (sender, mut stream) = create_event_stream();
        let partial = AssistantMessage::empty_for_model(&crate::faux::faux_model());

        let mut batch = Vec::with_capacity(16);
        let ptr_before = batch.as_ptr();
        let cap_before = batch.capacity();
        batch.push(AssistantMessageEvent::Start {
            partial: partial.clone(),
        });
        batch.push(AssistantMessageEvent::Done {
            reason: StopReason::Stop,
            message: partial.clone(),
        });

        assert!(sender.send_drain(&mut batch).await);
        assert!(batch.is_empty());
        assert_eq!(batch.capacity(), cap_before);
        assert_eq!(batch.as_ptr(), ptr_before);

        let final_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(final_msg.stop_reason, StopReason::Stop);

        drop(stream);
        batch.push(AssistantMessageEvent::Start { partial });
        assert!(!sender.send_drain(&mut batch).await);
        assert!(batch.is_empty());
        assert_eq!(batch.capacity(), cap_before);
        assert_eq!(batch.as_ptr(), ptr_before);
    }

    #[tokio::test]
    async fn stream_borrowed_default_delegates_to_stream_with_identical_context() {
        use std::sync::{Arc, Mutex};

        struct StreamOnlyProvider {
            recorded: Arc<Mutex<Vec<Context>>>,
        }

        impl LlmProvider for StreamOnlyProvider {
            fn stream(
                &self,
                model: &Model,
                context: &Context,
                _options: &StreamOptions,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> AssistantEventStream {
                crate::lock_recover(&self.recorded).push(context.clone());
                let (sender, stream) = create_event_stream();
                let msg = AssistantMessage::empty_for_model(model);
                let _ = sender.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: msg,
                });
                stream
            }
        }

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let provider = StreamOnlyProvider {
            recorded: Arc::clone(&recorded),
        };
        let model = crate::faux::faux_model();
        let expected_ctx = Context {
            system_prompt: Some("system instructions".to_string()),
            messages: vec![
                crate::types::Message::User(crate::types::UserMessage {
                    content: crate::types::UserContent::Text("hello".to_string()),
                    timestamp: 1,
                }),
            ],
            tools: Some(vec![crate::types::ToolDefinition {
                name: "read".to_string(),
                description: "Read a file".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }),
                input_examples: Vec::new(),
            }]),
        };

        let ctx_ref = crate::types::ContextRef::from(&expected_ctx);
        let mut stream = provider.stream_borrowed(
            &model,
            ctx_ref,
            &StreamOptions::default(),
            tokio_util::sync::CancellationToken::new(),
        );
        let final_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(final_msg.stop_reason, StopReason::Stop);

        let seen = crate::lock_recover(&recorded);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0], expected_ctx);
    }

    #[tokio::test]
    async fn dc_usage_terminal_once() {
        use std::sync::{Arc, Mutex};
        let (sender, mut stream) = create_event_stream();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        stream = stream.on_terminal(move |msg, complete| {
            crate::lock_recover(&seen_cb).push((msg.usage.input, msg.usage.output, complete));
        });

        let mut delta = AssistantMessage::empty_for_model(&crate::faux::faux_model());
        delta.usage.input = 99;
        assert!(sender.push(AssistantMessageEvent::Start { partial: delta.clone() }));
        assert!(sender.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "hi".to_string(),
            partial: delta,
        }));
        assert!(crate::lock_recover(&seen).is_empty());

        let mut err = AssistantMessage::empty_for_model(&crate::faux::faux_model());
        err.stop_reason = StopReason::Error;
        err.usage.input = 7;
        err.usage.output = 9;
        assert!(sender.push(AssistantMessageEvent::Error {
            reason: StopReason::Error,
            error: err.clone(),
        }));
        // Duplicate terminal must not fire the callback a second time.
        assert!(sender.push(AssistantMessageEvent::Done {
            reason: StopReason::Stop,
            message: err,
        }));
        drop(sender);

        let _ = stream.next().await;
        let _ = stream.next().await;
        let _ = stream.next().await;
        let _ = stream.next().await;
        assert_eq!(*crate::lock_recover(&seen), vec![(7, 9, false)]);
    }

    #[tokio::test]
    async fn dc_usage_missing_payload() {
        use crate::sse::SseEvent;
        let model = crate::faux::faux_model();

        // Anthropic: Done missing usage
        let (s1, mut r1) = create_event_stream();
        let mut a1 = crate::anthropic::AnthropicStreamState::new(&model);
        let flag1 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let f1 = std::sync::Arc::clone(&flag1);
        r1 = r1.on_terminal(move |_, ok| f1.store(ok, std::sync::atomic::Ordering::SeqCst));
        a1.process_events(
            &[
                SseEvent { event: Some("message_start".into()), data: r#"{"message":{"id":"m1"}}"#.into() },
                SseEvent { event: Some("message_stop".into()), data: "{}".into() },
            ],
            &s1,
        );
        a1.finish(&s1);
        let _ = r1.collect_final_message().await.unwrap();
        assert!(!flag1.load(std::sync::atomic::Ordering::SeqCst));

        // Anthropic: split input/output across two chunks, explicit output 0 => complete
        let (s2, mut r2) = create_event_stream();
        let mut a2 = crate::anthropic::AnthropicStreamState::new(&model);
        let flag2 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f2 = std::sync::Arc::clone(&flag2);
        r2 = r2.on_terminal(move |_, ok| f2.store(ok, std::sync::atomic::Ordering::SeqCst));
        a2.process_events(
            &[
                SseEvent {
                    event: Some("message_start".into()),
                    data: r#"{"message":{"id":"m2","usage":{"input_tokens":10}}}"#.into(),
                },
                SseEvent {
                    event: Some("message_delta".into()),
                    data: r#"{"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}"#.into(),
                },
                SseEvent { event: Some("message_stop".into()), data: "{}".into() },
            ],
            &s2,
        );
        a2.finish(&s2);
        let _ = r2.collect_final_message().await.unwrap();
        assert!(flag2.load(std::sync::atomic::Ordering::SeqCst));

        // OpenAI chat completions: missing completion_tokens => incomplete
        let (s3, mut r3) = create_event_stream();
        let mut o1 = crate::openai::OpenAiStreamState::new(&model);
        let flag3 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let f3 = std::sync::Arc::clone(&flag3);
        r3 = r3.on_terminal(move |_, ok| f3.store(ok, std::sync::atomic::Ordering::SeqCst));
        o1.process_chunk(
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":12}}"#,
            &s3,
        );
        o1.finish(&s3);
        let _ = r3.collect_final_message().await.unwrap();
        assert!(!flag3.load(std::sync::atomic::Ordering::SeqCst));

        // OpenAI Responses: explicit input_tokens & output_tokens=0 => complete; missing output => incomplete
        let (s4, mut r4) = create_event_stream();
        let mut resp1 = crate::openai_responses::OpenAiResponsesStreamState::new(&model);
        let flag4 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f4 = std::sync::Arc::clone(&flag4);
        r4 = r4.on_terminal(move |_, ok| f4.store(ok, std::sync::atomic::Ordering::SeqCst));
        resp1.process_chunk(
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":5,"output_tokens":0}}}"#,
            &s4,
        );
        resp1.finish(&s4);
        let _ = r4.collect_final_message().await.unwrap();
        assert!(flag4.load(std::sync::atomic::Ordering::SeqCst));

        let (s5, mut r5) = create_event_stream();
        let mut resp2 = crate::openai_responses::OpenAiResponsesStreamState::new(&model);
        let flag5 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let f5 = std::sync::Arc::clone(&flag5);
        r5 = r5.on_terminal(move |_, ok| f5.store(ok, std::sync::atomic::Ordering::SeqCst));
        resp2.process_chunk(
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":5}}}"#,
            &s5,
        );
        resp2.finish(&s5);
        let _ = r5.collect_final_message().await.unwrap();
        assert!(!flag5.load(std::sync::atomic::Ordering::SeqCst));

        // OpenAI Responses: split input_tokens and output_tokens across two chunks must retain both.
        let (s6, mut r6) = create_event_stream();
        let mut resp3 = crate::openai_responses::OpenAiResponsesStreamState::new(&model);
        let flag6 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f6 = std::sync::Arc::clone(&flag6);
        r6 = r6.on_terminal(move |_, ok| f6.store(ok, std::sync::atomic::Ordering::SeqCst));
        resp3.process_chunk(
            r#"{"type":"response.in_progress","response":{"usage":{"input_tokens":14,"input_tokens_details":{"cached_tokens":4}}}}"#,
            &s6,
        );
        resp3.process_chunk(
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"output_tokens":6}}}"#,
            &s6,
        );
        resp3.finish(&s6);
        let msg6 = r6.collect_final_message().await.unwrap();
        assert!(flag6.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(msg6.usage.input, 10);
        assert_eq!(msg6.usage.cache_read, 4);
        assert_eq!(msg6.usage.output, 6);

        // Chained .on_terminal callbacks must both fire once on the first terminal event.
        let (s7, r7) = create_event_stream();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h1 = std::sync::Arc::clone(&hits);
        let h2 = std::sync::Arc::clone(&hits);
        let mut r7 = r7
            .on_terminal(move |_, _| {
                h1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .on_terminal(move |_, _| {
                h2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            });
        s7.push(AssistantMessageEvent::Done {
            reason: StopReason::Stop,
            message: AssistantMessage::empty_for_model(&model),
        });
        let _ = r7.collect_final_message().await.unwrap();
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
