//! Shared SSE HTTP stream driver for LLM providers.

use std::collections::HashMap;
use std::time::Duration;

use futures::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;

use crate::retry::{
    collect_header_secrets, drain_stream_for_keepalive, retry_failure_event,
    send_with_retry_with_secrets, RetryPolicy, DEFAULT_STREAM_CHUNK_TIMEOUT,
};
use crate::sse::{SseEvent, SseParser};
use crate::stream::{
    create_event_stream, redact_stream_error, AssistantEventSender, AssistantEventStream,
};
use crate::types::{AssistantMessage, AssistantMessageEvent, Model, StopReason, StreamOptions};

const SSE_OVERFLOW_ERROR: &str = "SSE event exceeded maximum buffer size (16 MiB)";
pub(crate) const MAX_STREAM_CONTENT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_STREAM_CONTENT_BLOCKS: usize = 4_096;
const STREAM_CONTENT_BYTES_OVERFLOW_ERROR: &str =
    "SSE stream exceeded maximum accumulated content size (16 MiB)";
const STREAM_CONTENT_BLOCKS_OVERFLOW_ERROR: &str =
    "SSE stream exceeded maximum content block count (4096)";

pub(crate) fn check_add_stream_bytes(total: &mut usize, add: usize) -> Result<(), &'static str> {
    let next = total.saturating_add(add);
    if next > MAX_STREAM_CONTENT_BYTES {
        return Err(STREAM_CONTENT_BYTES_OVERFLOW_ERROR);
    }
    *total = next;
    Ok(())
}

pub(crate) fn check_new_stream_block(
    total_blocks: usize,
    open_slots: usize,
) -> Result<(), &'static str> {
    if total_blocks >= MAX_STREAM_CONTENT_BLOCKS || open_slots >= MAX_STREAM_CONTENT_BLOCKS {
        return Err(STREAM_CONTENT_BLOCKS_OVERFLOW_ERROR);
    }
    Ok(())
}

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
    pub max_retries: Option<u32>,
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

/// Collects credential-bearing values (API key + URL secrets + auth-like custom headers) for error redaction.
pub(crate) fn collect_request_secrets(
    raw_url: &str,
    api_key: Option<&str>,
    model_headers: Option<&HashMap<String, String>>,
    option_headers: Option<&HashMap<String, String>>,
) -> Vec<String> {
    let mut secrets: Vec<String> = api_key.map(str::to_string).into_iter().collect();
    crate::http_safety::collect_url_secrets(raw_url, &mut secrets);
    collect_header_secrets(&mut secrets, model_headers);
    collect_header_secrets(&mut secrets, option_headers);
    secrets
}

/// Redacts `msg` against `secrets` and emits a terminal `AssistantMessageEvent::Error`.
pub(crate) async fn emit_stream_error(
    sender: &AssistantEventSender,
    model: &Model,
    msg: &str,
    secrets: &[String],
) {
    let mut err_msg = AssistantMessage::empty_for_model(model);
    err_msg.stop_reason = StopReason::Error;
    err_msg.error_message = Some(redact_stream_error(secrets, msg));
    let _ = sender
        .send(AssistantMessageEvent::Error {
            reason: StopReason::Error,
            error: err_msg,
        })
        .await;
}

/// Records usage presence and synchronously pushes buffered events to `sender`.
pub(crate) fn flush_events(
    sender: &AssistantEventSender,
    saw_input_usage: bool,
    saw_output_usage: bool,
    events: Vec<AssistantMessageEvent>,
) {
    sender.record_usage_presence(saw_input_usage, saw_output_usage);
    for ev in events {
        // Sync test/diagnostic path: a full/closed channel drops the event
        // by design (runtime uses send_drain_cancellable instead).
        let _ = sender.push(ev);
    }
}

/// Extracts a JSON integer field as `usize` without falling back to index `0` or truncating.
pub(crate) fn parse_sse_index(json: &serde_json::Value, key: &str) -> Option<usize> {
    json.get(key)
        .and_then(|v| v.as_u64())
        .and_then(|n| usize::try_from(n).ok())
}

/// Extracts a tool call's JSON arguments string and whether it arrived as a JSON object/array.
pub(crate) fn extract_json_arguments(val: Option<&serde_json::Value>) -> Option<(String, bool)> {
    match val {
        Some(serde_json::Value::String(s)) => Some((s.clone(), false)),
        Some(v @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
            serde_json::to_string(v).ok().map(|s| (s, true))
        }
        _ => None,
    }
}

/// Spawns a provider SSE stream task that collects secrets up front, validates the URL,
/// builds headers, and drives the SSE byte stream with consistent redacted error reporting.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_sse_provider_stream<D, H, S>(
    client: reqwest::Client,
    model: Model,
    options: StreamOptions,
    api_key: Option<String>,
    raw_url: String,
    body_res: Result<Vec<u8>, String>,
    build_headers: H,
    make_state: S,
    cancel: CancellationToken,
) -> AssistantEventStream
where
    D: SseStreamStateDriver + 'static,
    H: FnOnce(
            &Model,
            &StreamOptions,
            Option<&str>,
            &mut reqwest::header::HeaderMap,
        ) -> Result<(), String>
        + Send
        + 'static,
    S: FnOnce(&Model, Vec<String>) -> D + Send + 'static,
{
    let (sender, stream) = create_event_stream();
    tokio::spawn(async move {
        let secrets_owned = collect_request_secrets(
            &raw_url,
            api_key.as_deref(),
            model.headers.as_ref(),
            options.headers.as_ref(),
        );
        let body_bytes = match body_res {
            Ok(b) => bytes::Bytes::from(b),
            Err(msg) => {
                emit_stream_error(&sender, &model, &msg, &secrets_owned).await;
                return;
            }
        };
        let url = match crate::http_safety::validate_provider_url(&raw_url) {
            Ok(parsed) => parsed.to_string(),
            Err(err) => {
                emit_stream_error(&sender, &model, &err.to_string(), &secrets_owned).await;
                return;
            }
        };
        let mut header_map = reqwest::header::HeaderMap::new();
        header_map.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        header_map.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("text/event-stream"),
        );
        if let Err(msg) = build_headers(&model, &options, api_key.as_deref(), &mut header_map) {
            emit_stream_error(&sender, &model, &msg, &secrets_owned).await;
            return;
        }
        let mut state = make_state(&model, secrets_owned.clone());
        let req = SseStreamRequest {
            max_retries: options.max_retries,
            url,
            headers: header_map,
            body: body_bytes,
            secret_values: &secrets_owned,
            model: &model,
        };
        run_sse_http_stream(&client, req, &mut state, sender, cancel).await;
    });
    stream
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
    let mut policy = RetryPolicy::default();
    if let Some(cap) = req.max_retries {
        policy.max_retries = policy.max_retries.min(cap);
    }
    let resp = tokio::select! {
        biased;
        _ = sender.closed() => return,
        res = send_with_retry_with_secrets(
            || {
                client
                    .post(&req.url)
                    .headers(req.headers.clone())
                    .body(req.body.clone())
            },
            &policy,
            &cancel,
            &secret_refs,
        ) => match res {
            Ok(r) => r,
            Err(failure) => {
                sender.send(retry_failure_event(failure, req.model)).await;
                return;
            }
        },
    };

    drive_sse_byte_stream(resp.bytes_stream(), state, sender, &cancel).await;
}

/// Drives an SSE byte stream through `SseParser` and `SseStreamStateDriver` until completion or failure.
pub(crate) async fn drive_sse_byte_stream<S, B, E, D>(
    byte_stream: S,
    state: &mut D,
    sender: AssistantEventSender,
    cancel: &CancellationToken,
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
        DEFAULT_STREAM_CHUNK_TIMEOUT,
    )
    .await;
}

async fn finish_cleared_and_send<D: SseStreamStateDriver>(
    state: &mut D,
    batch: &mut Vec<AssistantMessageEvent>,
    sender: &AssistantEventSender,
    cancel: &CancellationToken,
) {
    batch.clear();
    state.finish_into(batch);
    let (has_in, has_out) = state.usage_presence();
    sender.record_usage_presence(has_in, has_out);
    sender.send_drain_cancellable(batch, cancel).await;
}

async fn drive_sse_byte_stream_with_timeout<S, B, E, D>(
    mut byte_stream: S,
    state: &mut D,
    sender: AssistantEventSender,
    cancel: &CancellationToken,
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
                finish_cleared_and_send(state, &mut batch, &sender, cancel).await;
                return;
            }
            _ = sender.closed() => {
                return;
            }
            chunk_opt = tokio::time::timeout(chunk_timeout, byte_stream.next()) => {
                match chunk_opt {
                    Ok(Some(Ok(bytes))) => {
                        events.clear();
                        sse_parser.feed_bytes_into(bytes.as_ref(), &mut events);
                        if sse_parser.has_overflowed() {
                            state.mark_error(SSE_OVERFLOW_ERROR.to_string());
                            finish_cleared_and_send(state, &mut batch, &sender, cancel).await;
                            return;
                        }
                        batch.clear();
                        for ev in &events {
                            state.process_sse_event(ev, &mut batch);
                        }
                        let done = state.is_done();
                        let (has_in, has_out) = state.usage_presence();
                        sender.record_usage_presence(has_in, has_out);
                        if !sender.send_drain_cancellable(&mut batch, cancel).await {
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
                        state.mark_error(e.into_error_message());
                        finish_cleared_and_send(state, &mut batch, &sender, cancel).await;
                        return;
                    }
                    Err(_) => {
                        state.mark_error(if chunk_timeout >= Duration::from_secs(1) {
                            format!(
                                "Stream read timed out after {} seconds",
                                chunk_timeout.as_secs()
                            )
                        } else {
                            format!(
                                "Stream read timed out after {}ms",
                                chunk_timeout.as_millis()
                            )
                        });
                        finish_cleared_and_send(state, &mut batch, &sender, cancel).await;
                        return;
                    }
                    Ok(None) => break,
                }
            }
        }
    }

    events.clear();
    sse_parser.finish_into(&mut events);
    batch.clear();
    if sse_parser.has_overflowed() {
        state.mark_error(SSE_OVERFLOW_ERROR.to_string());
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
    sender.send_drain_cancellable(&mut batch, cancel).await;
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

        drive_sse_byte_stream(byte_stream, &mut driver, sender, &cancel).await;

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
            drive_sse_byte_stream(byte_stream, &mut d, sender2, &cancel2).await;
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
            Duration::from_millis(20),
        )
        .await;

        assert!(driver.is_done());
        assert_eq!(
            driver.mark_error_calls,
            vec!["Stream read timed out after 20ms"]
        );
        let err_msg = stream.collect_final_message().await.unwrap();
        assert_eq!(err_msg.stop_reason, StopReason::Error);
    }

    #[tokio::test]
    async fn sse_driver_aborts_on_dropped_receiver_and_preempts_full_channel_on_cancel() {
        // Dropped receiver exits idle read promptly without waiting for chunk timeout.
        let byte_stream = futures::stream::pending::<Result<Bytes, String>>();
        let (sender, stream) = create_event_stream();
        drop(stream);
        let cancel = CancellationToken::new();
        let mut driver = MockDriver::new(Vec::new());
        tokio::time::timeout(
            Duration::from_millis(100),
            drive_sse_byte_stream_with_timeout(
                byte_stream,
                &mut driver,
                sender,
                &cancel,
                Duration::from_secs(30),
            ),
        )
        .await
        .expect("dropped receiver must abort idle SSE read immediately");

        // Cancel preempts blocked send_drain on a full channel.
        let (sender2, _stream2) = crate::stream::create_event_stream_with_capacity(1);
        let cancel2 = CancellationToken::new();
        let dummy = AssistantMessage::empty_for_model(&Model::default());
        assert!(sender2.push(AssistantMessageEvent::Start {
            partial: dummy.clone(),
        }));
        let mut batch = vec![AssistantMessageEvent::Done {
            reason: StopReason::Stop,
            message: dummy,
        }];
        let cancel_bg = cancel2.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_bg.cancel();
        });
        let sent = tokio::time::timeout(
            Duration::from_millis(200),
            sender2.send_drain_cancellable(&mut batch, &cancel2),
        )
        .await
        .expect("cancel must preempt blocked send_drain");
        assert!(!sent);
    }
}
