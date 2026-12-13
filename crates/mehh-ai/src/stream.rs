use crate::types::{
    AssistantMessage, AssistantMessageEvent, Context, ContextRef, Model, StopReason, StreamOptions,
};
use anyhow::{anyhow, Result};
use tokio::sync::mpsc::{channel, Receiver, Sender};

pub(crate) fn redact_stream_error(secrets: &[String], msg: &str) -> String {
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    crate::oauth::redact_error_body_with_limit(msg, &refs, 4096)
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
}

impl AssistantEventSender {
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

    pub async fn send_batch(&self, events: Vec<AssistantMessageEvent>) -> bool {
        for event in events {
            if self.sender.send(event).await.is_err() {
                return false;
            }
        }
        true
    }

    /// Drains and sends all queued events while retaining `events`'s backing allocation.
    pub async fn send_drain(&self, events: &mut Vec<AssistantMessageEvent>) -> bool {
        for event in events.drain(..) {
            if self.sender.send(event).await.is_err() {
                return false;
            }
        }
        true
    }

    pub(crate) fn blocking_send(&self, event: AssistantMessageEvent) -> bool {
        self.sender.blocking_send(event).is_ok()
    }
}

pub struct AssistantEventStream {
    receiver: Receiver<AssistantMessageEvent>,
}

impl AssistantEventStream {
    pub async fn next(&mut self) -> Option<AssistantMessageEvent> {
        self.receiver.recv().await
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
    (
        AssistantEventSender { sender },
        AssistantEventStream { receiver },
    )
}

pub trait LlmProvider: Send + Sync {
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
}
