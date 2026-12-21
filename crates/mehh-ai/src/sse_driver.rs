//! Shared SSE HTTP stream driver for LLM providers.

use std::time::Duration;

use futures::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::retry::{
    drain_stream_for_keepalive, redact_error_body_with_limit, retry_failure_event,
    send_with_retry_with_secrets, RetryPolicy, DEFAULT_STREAM_CHUNK_TIMEOUT,
};
use crate::sse::{SseEvent, SseParser};
use crate::stream::AssistantEventSender;
use crate::types::{AssistantMessageEvent, Model};

/// Driver interface bridging provider-specific SSE stream state machines to the shared HTTP driver.
pub(crate) trait SseStreamStateDriver: Send {
    fn process_sse_event(&mut self, ev: &SseEvent, out: &mut Vec<AssistantMessageEvent>);
    fn mark_error(&mut self, msg: String);
    fn mark_aborted(&mut self, msg: &str);
    fn finish_into(&mut self, out: &mut Vec<AssistantMessageEvent>);
    fn usage_presence(&self) -> (bool, bool) {
        (false, false)
    }
    fn is_done(&self) -> bool;
    fn received_terminal(&self) -> bool;
    fn premature_eof_message(&self) -> &'static str;
}

/// Request metadata needed by `run_sse_http_stream` to execute and redact an SSE POST request.
pub(crate) struct SseStreamRequest<'a> {
    pub url: String,
    pub headers: reqwest::header::HeaderMap,
    pub body: bytes::Bytes,
    pub secret_values: &'a [String],
    pub model: &'a Model,
}

/// Normalizes a stream chunk error into a sanitized string suitable for redaction.
pub(crate) trait StreamChunkError {
    fn into_error_message(self) -> String;
}

impl StreamChunkError for reqwest::Error {
    fn into_error_message(self) -> String {
        self.without_url().to_string()
    }
}

/// Executes an HTTP SSE POST request with retries and drives the resulting byte stream.
pub(crate) async fn run_sse_http_stream<D: SseStreamStateDriver>(
    client: &reqwest::Client,
    req: SseStreamRequest<'_>,
    state: &mut D,
    sender: AssistantEventSender,
    cancel: CancellationToken,
) {
    let secret_refs: Vec<&str> = req.secret_values.iter().map(String::as_str).collect();
    let resp = match send_with_retry_with_secrets(
        || {
            client
                .post(&req.url)
                .headers(req.headers.clone())
                .body(req.body.clone())
        },
        &RetryPolicy::default(),
        &cancel,
        &secret_refs,
    )
    .await
    {
        Ok(r) => r,
        Err(failure) => {
            sender.send(retry_failure_event(failure, req.model)).await;
            return;
        }
    };

    drive_sse_byte_stream(
        resp.bytes_stream(),
        state,
        sender,
        &cancel,
        req.secret_values,
    )
    .await;
}

/// Drives an SSE byte stream through `SseParser` and `SseStreamStateDriver` until completion or failure.
pub(crate) async fn drive_sse_byte_stream<S, B, E, D>(
    byte_stream: S,
    state: &mut D,
    sender: AssistantEventSender,
    cancel: &CancellationToken,
    secret_values: &[String],
) where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: StreamChunkError,
    D: SseStreamStateDriver,
{
    drive_sse_byte_stream_with_timeout(
        byte_stream,
        state,
        sender,
        cancel,
        secret_values,
        DEFAULT_STREAM_CHUNK_TIMEOUT,
    )
    .await;
}

async fn finish_cleared_and_send<D: SseStreamStateDriver>(
    state: &mut D,
    batch: &mut Vec<AssistantMessageEvent>,
    sender: &AssistantEventSender,
) {
    batch.clear();
    state.finish_into(batch);
    let (has_in, has_out) = state.usage_presence();
    sender.record_usage_presence(has_in, has_out);
    sender.send_drain(batch).await;
}

async fn drive_sse_byte_stream_with_timeout<S, B, E, D>(
    mut byte_stream: S,
    state: &mut D,
    sender: AssistantEventSender,
    cancel: &CancellationToken,
    secret_values: &[String],
    chunk_timeout: Duration,
) where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: StreamChunkError,
    D: SseStreamStateDriver,
{
    let mut sse_parser = SseParser::new();
    let mut events = Vec::new();
    let mut batch = Vec::new();

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                state.mark_aborted("Request was cancelled");
                finish_cleared_and_send(state, &mut batch, &sender).await;
                return;
            }
            chunk_opt = tokio::time::timeout(chunk_timeout, byte_stream.next()) => {
                match chunk_opt {
                    Ok(Some(Ok(bytes))) => {
                        events.clear();
                        sse_parser.feed_bytes_into(bytes.as_ref(), &mut events);
                        if sse_parser.has_overflowed() {
                            state.mark_error(
                                "SSE event exceeded maximum buffer size (16 MiB)".to_string(),
                            );
                            finish_cleared_and_send(state, &mut batch, &sender).await;
                            return;
                        }
                        batch.clear();
                        for ev in &events {
                            state.process_sse_event(ev, &mut batch);
                        }
                        let done = state.is_done();
                        let (has_in, has_out) = state.usage_presence();
                        sender.record_usage_presence(has_in, has_out);
                        if !sender.send_drain(&mut batch).await {
                            return;
                        }
                        if done {
                            // Close the consumer stream immediately before draining keepalive bytes.
                            drop(sender);
                            drain_stream_for_keepalive(&mut byte_stream).await;
                            return;
                        }
                    }
                    Ok(Some(Err(e))) => {
                        let secret_refs: Vec<&str> =
                            secret_values.iter().map(String::as_str).collect();
                        state.mark_error(redact_error_body_with_limit(
                            &e.into_error_message(),
                            &secret_refs,
                            4096,
                        ));
                        finish_cleared_and_send(state, &mut batch, &sender).await;
                        return;
                    }
                    Err(_) => {
                        state.mark_error(format!(
                            "Stream read timed out after {} seconds",
                            chunk_timeout.as_secs()
                        ));
                        finish_cleared_and_send(state, &mut batch, &sender).await;
                        return;
                    }
                    Ok(None) => break,
                }
            }
        }
    }

    if sse_parser.has_overflowed() {
        state.mark_error("SSE event exceeded maximum buffer size (16 MiB)".to_string());
        finish_cleared_and_send(state, &mut batch, &sender).await;
        return;
    }

    events.clear();
    sse_parser.finish_into(&mut events);
    batch.clear();
    if sse_parser.has_overflowed() {
        state.mark_error("SSE event exceeded maximum buffer size (16 MiB)".to_string());
    } else if sse_parser.has_pending_bytes() {
        state.mark_error(state.premature_eof_message().to_string());
    } else {
        for ev in &events {
            state.process_sse_event(ev, &mut batch);
        }
        if !state.received_terminal() {
            state.mark_error(state.premature_eof_message().to_string());
        }
    }
    state.finish_into(&mut batch);
    let (has_in, has_out) = state.usage_presence();
    sender.record_usage_presence(has_in, has_out);
    sender.send_drain(&mut batch).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::MAX_SSE_BUFFER_BYTES;
    use crate::stream::create_event_stream;
    use crate::types::{AssistantContentBlock, AssistantMessage, StopReason, TextContent};
    use bytes::Bytes;
    use futures::StreamExt;

    impl StreamChunkError for String {
        fn into_error_message(self) -> String {
            self
        }
    }

    impl StreamChunkError for &'static str {
        fn into_error_message(self) -> String {
            self.to_string()
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct BufferObservation {
        entry_len: usize,
        exit_cap: usize,
        exit_ptr: usize,
    }

    struct MockDriver {
        output: AssistantMessage,
        started: bool,
        done: bool,
        received_terminal: bool,
        secrets: Vec<String>,
        observations: Vec<BufferObservation>,
        mark_aborted_calls: Vec<String>,
        mark_error_calls: Vec<String>,
    }

    impl MockDriver {
        fn new(secrets: Vec<String>) -> Self {
            Self {
                output: AssistantMessage::empty_for_model(&crate::faux::faux_model()),
                started: false,
                done: false,
                received_terminal: false,
                secrets,
                observations: Vec::new(),
                mark_aborted_calls: Vec::new(),
                mark_error_calls: Vec::new(),
            }
        }
    }

    impl SseStreamStateDriver for MockDriver {
        fn process_sse_event(&mut self, ev: &SseEvent, out: &mut Vec<AssistantMessageEvent>) {
            let entry_len = out.len();
            if !self.started {
                self.started = true;
                out.push(AssistantMessageEvent::Start {
                    partial: self.output.clone(),
                });
            }
            if ev.data == "[DONE]" {
                self.received_terminal = true;
                SseStreamStateDriver::finish_into(self, out);
                self.observations.push(BufferObservation {
                    entry_len,
                    exit_cap: out.capacity(),
                    exit_ptr: out.as_ptr() as usize,
                });
                return;
            }
            if ev.data == "burst" {
                for i in 0..4 {
                    let text = format!("part-{i}");
                    self.output
                        .content
                        .push(AssistantContentBlock::Text(TextContent {
                            text: text.clone(),
                            text_signature: None,
                        }));
                    out.push(AssistantMessageEvent::TextDelta {
                        content_index: self.output.content.len() - 1,
                        delta: text,
                        partial: self.output.clone(),
                    });
                }
                self.observations.push(BufferObservation {
                    entry_len,
                    exit_cap: out.capacity(),
                    exit_ptr: out.as_ptr() as usize,
                });
                return;
            }
            self.output
                .content
                .push(AssistantContentBlock::Text(TextContent {
                    text: ev.data.clone(),
                    text_signature: None,
                }));
            out.push(AssistantMessageEvent::TextDelta {
                content_index: self.output.content.len() - 1,
                delta: ev.data.clone(),
                partial: self.output.clone(),
            });
            self.observations.push(BufferObservation {
                entry_len,
                exit_cap: out.capacity(),
                exit_ptr: out.as_ptr() as usize,
            });
        }

        fn mark_error(&mut self, msg: String) {
            self.mark_error_calls.push(msg.clone());
            crate::stream::mark_stream_status(
                &mut self.output,
                &self.secrets,
                StopReason::Error,
                &msg,
            );
        }

        fn mark_aborted(&mut self, msg: &str) {
            self.mark_aborted_calls.push(msg.to_string());
            crate::stream::mark_stream_status(
                &mut self.output,
                &self.secrets,
                StopReason::Aborted,
                msg,
            );
        }

        fn finish_into(&mut self, out: &mut Vec<AssistantMessageEvent>) {
            if !self.done {
                self.done = true;
                if self.output.stop_reason.is_terminal_failure() {
                    out.push(AssistantMessageEvent::Error {
                        reason: self.output.stop_reason,
                        error: self.output.clone(),
                    });
                } else {
                    out.push(AssistantMessageEvent::Done {
                        reason: self.output.stop_reason,
                        message: self.output.clone(),
                    });
                }
            }
        }

        fn is_done(&self) -> bool {
            self.done
        }

        fn received_terminal(&self) -> bool {
            self.received_terminal
        }

        fn premature_eof_message(&self) -> &'static str {
            "Mock stream ended prematurely"
        }
    }

    #[tokio::test]
    async fn sse_driver_reuses_buffers_and_completes_on_terminal_event() {
        let chunks: Vec<Result<Bytes, String>> = vec![
            Ok(Bytes::from_static(b"data: burst\n\n")),
            Ok(Bytes::from_static(b"data: follow-up\n\n")),
            Ok(Bytes::from_static(b"data: [DONE]\n\n")),
        ];
        let byte_stream = futures::stream::iter(chunks);
        let mut driver = MockDriver::new(Vec::new());
        let (sender, mut stream) = create_event_stream();
        let cancel = CancellationToken::new();

        drive_sse_byte_stream(byte_stream, &mut driver, sender, &cancel, &[]).await;

        assert!(driver.is_done());
        assert!(driver.received_terminal());
        assert!(driver.mark_error_calls.is_empty());
        assert!(driver.mark_aborted_calls.is_empty());
        assert_eq!(driver.observations.len(), 3);

        // Chunk 1 grew `batch` capacity >= 5 (Start + 4 burst deltas).
        // Chunks 2 and 3 must reuse the exact same drained backing allocation.
        assert!(driver.observations[0].exit_cap >= 5);
        assert_eq!(driver.observations[1].entry_len, 0);
        assert_eq!(driver.observations[1].exit_cap, driver.observations[0].exit_cap);
        assert_eq!(driver.observations[1].exit_ptr, driver.observations[0].exit_ptr);
        assert_eq!(driver.observations[2].entry_len, 0);
        assert_eq!(driver.observations[2].exit_cap, driver.observations[0].exit_cap);
        assert_eq!(driver.observations[2].exit_ptr, driver.observations[0].exit_ptr);

        let final_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(final_msg.stop_reason, StopReason::Stop);
        assert_eq!(final_msg.content.len(), 5);
    }

    #[tokio::test]
    async fn sse_driver_marks_premature_eof_when_no_terminal_event() {
        // Case 1: complete SSE event without terminal marker.
        let chunks: Vec<Result<Bytes, String>> = vec![Ok(Bytes::from_static(b"data: hello\n\n"))];
        let mut driver = MockDriver::new(Vec::new());
        let (sender, mut stream) = create_event_stream();
        let cancel = CancellationToken::new();

        drive_sse_byte_stream(
            futures::stream::iter(chunks),
            &mut driver,
            sender,
            &cancel,
            &[],
        )
        .await;

        assert_eq!(driver.mark_error_calls, vec!["Mock stream ended prematurely"]);
        let final_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(final_msg.stop_reason, StopReason::Error);
        assert_eq!(
            final_msg.error_message.as_deref(),
            Some("Mock stream ended prematurely")
        );

        // Case 2: truncated SSE frame leaving pending bytes at EOF.
        let truncated_chunks: Vec<Result<Bytes, String>> =
            vec![Ok(Bytes::from_static(b"event: delta\nda"))];
        let mut truncated_driver = MockDriver::new(Vec::new());
        let (sender2, mut stream2) = create_event_stream();

        drive_sse_byte_stream(
            futures::stream::iter(truncated_chunks),
            &mut truncated_driver,
            sender2,
            &cancel,
            &[],
        )
        .await;

        assert_eq!(
            truncated_driver.mark_error_calls,
            vec!["Mock stream ended prematurely"]
        );
        let final_msg2 = stream2.collect_final_message().await.unwrap();
        assert_eq!(final_msg2.stop_reason, StopReason::Error);
        assert_eq!(
            final_msg2.error_message.as_deref(),
            Some("Mock stream ended prematurely")
        );
    }

    #[tokio::test]
    async fn sse_driver_marks_aborted_on_cancel() {
        let chunks: Vec<Result<Bytes, String>> = vec![Ok(Bytes::from_static(b"data: hello\n\n"))];
        let mut driver = MockDriver::new(Vec::new());
        let (sender, mut stream) = create_event_stream();
        let cancel = CancellationToken::new();
        cancel.cancel();

        drive_sse_byte_stream(
            futures::stream::iter(chunks),
            &mut driver,
            sender,
            &cancel,
            &[],
        )
        .await;

        assert_eq!(driver.mark_aborted_calls, vec!["Request was cancelled"]);
        assert!(driver.is_done());
        let final_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(final_msg.stop_reason, StopReason::Aborted);
        assert_eq!(
            final_msg.error_message.as_deref(),
            Some("Request was cancelled")
        );
    }

    #[tokio::test]
    async fn sse_driver_marks_error_on_sse_overflow() {
        let oversized = vec![b'x'; MAX_SSE_BUFFER_BYTES + 128];
        let chunks: Vec<Result<Bytes, String>> = vec![Ok(Bytes::from(oversized))];
        let mut driver = MockDriver::new(Vec::new());
        let (sender, mut stream) = create_event_stream();
        let cancel = CancellationToken::new();

        drive_sse_byte_stream(
            futures::stream::iter(chunks),
            &mut driver,
            sender,
            &cancel,
            &[],
        )
        .await;

        assert_eq!(
            driver.mark_error_calls,
            vec!["SSE event exceeded maximum buffer size (16 MiB)"]
        );
        assert!(driver.is_done());
        let final_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(final_msg.stop_reason, StopReason::Error);
        assert_eq!(
            final_msg.error_message.as_deref(),
            Some("SSE event exceeded maximum buffer size (16 MiB)")
        );
    }

    #[tokio::test]
    async fn sse_driver_redacts_stream_error_and_drops_sender_before_keepalive_drain() {
        let secrets = vec!["secret-tok-123".to_string()];
        let chunks: Vec<Result<Bytes, String>> = vec![Err(
            "transport boom with secret-tok-123".to_string(),
        )];
        let mut driver = MockDriver::new(secrets.clone());
        let (sender, mut stream) = create_event_stream();
        let cancel = CancellationToken::new();

        drive_sse_byte_stream(
            futures::stream::iter(chunks),
            &mut driver,
            sender,
            &cancel,
            &secrets,
        )
        .await;

        let err_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(err_msg.stop_reason, StopReason::Error);
        let text = err_msg.error_message.as_deref().unwrap();
        assert!(!text.contains("secret-tok-123"), "secret leaked: {text}");

        // Verify drop(sender) closes the event channel before keepalive drain waits 250ms.
        let byte_stream = futures::stream::iter(vec![Ok::<Bytes, String>(Bytes::from_static(
            b"data: [DONE]\n\n",
        ))])
        .chain(futures::stream::pending());
        let (sender2, mut stream2) = create_event_stream();
        let cancel2 = CancellationToken::new();
        let handle = tokio::spawn(async move {
            let mut d = MockDriver::new(Vec::new());
            drive_sse_byte_stream(byte_stream, &mut d, sender2, &cancel2, &[]).await;
        });

        let events = tokio::time::timeout(Duration::from_millis(150), async {
            let mut out = Vec::new();
            while let Some(ev) = stream2.next().await {
                out.push(ev);
            }
            out
        })
        .await
        .expect("event stream must close immediately before keepalive drain timeout");
        assert!(
            !handle.is_finished(),
            "keepalive drain must still be pending when event stream closes"
        );
        assert!(matches!(
            events.last(),
            Some(AssistantMessageEvent::Done { .. })
        ));
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn sse_driver_marks_error_on_chunk_timeout() {
        let byte_stream = futures::stream::pending::<Result<Bytes, String>>();
        let mut driver = MockDriver::new(Vec::new());
        let (sender, mut stream) = create_event_stream();
        let cancel = CancellationToken::new();

        drive_sse_byte_stream_with_timeout(
            byte_stream,
            &mut driver,
            sender,
            &cancel,
            &[],
            Duration::from_millis(20),
        )
        .await;

        assert!(driver.is_done());
        assert_eq!(
            driver.mark_error_calls,
            vec!["Stream read timed out after 0 seconds"]
        );
        let err_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(err_msg.stop_reason, StopReason::Error);
    }
}
