# Mehhcode Optimization Track 1 (`mehh-ai` & `mehh-agent` Streaming, Caching & Zero-Clone Loop) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Eliminate $O(N^2)$ tool-call argument streaming, OpenRouter `reasoning_details` bloat and post-compaction cache misses, SSE buffer churn/duplication, unchecked usage addition, and per-turn history/tool cloning across `mehh-ai` and `mehh-agent`.

**Architecture:** Track 1 hardens Layer 0 (`mehh-ai`) and Layer 1 (`mehh-agent`) in dependency order: deferred tool-arg streaming (R1), OpenRouter request caching/filtering (T2), zero-churn SSE parsing (R5), shared SSE HTTP stream driver (Q1), shared `Usage::saturating_add_assign` and OpenAI error formatting (Q3), and zero-clone `ContextRef`/`LlmProvider::stream_borrowed` + `.expect()` removal in `agent_loop.rs` (R2 + Q4). All changes preserve existing public structs (`Context`, `LlmProvider::stream`, `BeforeToolCallContext`, `AfterToolCallContext`) and guardrail contracts.

**Tech Stack:** Rust 2021 workspace (`mehh-ai`, `mehh-agent`, `mehh-codemode`, `mehh-coding-agent`), `tokio` 1.x, `reqwest` 0.12, `serde`/`serde_json`, Windows PowerShell 5.1.

**Spec:** User Optimization Priority Matrix (R1 [P0], T2 [P1], R5 [P1], Q1 [P2], Q3 [P2], R2 [P1], Q4 [`agent_loop.rs`]) + `AGENTS.md` + `crates/mehh-cli/tests/{workspace_guardrails,anti_drift_guardrails,wiring_contracts}.rs`.

## Global Constraints

- Rust Edition 2021; Windows PowerShell 5.1 (`;` chaining, never `&&`; write UTF-8 without BOM).
- Zero `.unwrap()`, `panic!()`, `dbg!()`, `todo!()`, `unimplemented!()`, `await_holding_lock`, or `#[allow(clippy::unwrap_used|clippy::panic|warnings)]` in production code.
- Zero raw supplementary emoji characters (`U+1F300..=U+1FAFF`) anywhere in `.rs` files (including `#[cfg(test)]` blocks inside non-`tests.rs` files — use `\u{...}` escapes).
- Every real `LlmProvider` file in `crates/mehh-ai/src/` MUST directly contain `validate_provider_url(` (`anti_drift_guardrails.rs:2229`).
- All `reqwest::Client` construction stays exclusively in `crates/mehh-ai/src/http_safety.rs`.
- Layer 0 (`mehh-ai`) has zero `mehh-*` deps; Layer 1 (`mehh-agent`) depends only on `mehh-ai`.
- Run targeted checks only (`cargo clippy --no-deps -p <crate> --lib --bins -- -D clippy::unwrap_used -D clippy::panic`, `cargo test -p <crate> --lib|--test <file>`); never run `cargo build --release` or full-workspace test suites locally.
- Run an independent `/requesting-code-review` gate after each task before proceeding to the next.

## Review Focus

- Deferred `ToolCallArgumentsStream::new_deferred()` receiving > `MAX_TOOL_ARGS_BYTES` (16 MiB) across chunks must still flip `overflowed = true`, stop growing `text`, and return `arguments_error` in `finish()` (pinned in Task 1).
- OpenRouter `anthropic/*` and `google/gemini-3*` multi-turn requests must preserve historical `reasoning_details` across user turns, while other OpenRouter models (`deepseek/*`, `qwen/*`, `moonshotai/*`) must drop `reasoning_details` outside `in_active_turn` (pinned in Task 2).
- OpenRouter Anthropic post-compaction request with 2 leading system messages (`[static_system, compaction_summary]`) + tools + rolling user/tool turns must keep `cache_control` on `messages[0]` and total breakpoints <= 4 (pinned in Task 2).
- `SseParser::feed_bytes_into` after a large (> 64 KiB) single line followed by small chunks must shrink `raw_buffer` back to `<= 4096` bytes without breaking split multi-byte UTF-8 lines (pinned in Task 3).
- `LlmProvider::stream_borrowed` called on an external/test provider that only implements `LlmProvider::stream` must seamlessly delegate via the default method with identical `Context` payload (pinned in Task 6).

---

### Task 1 (R1 — P0): Deferred Tool-Call Argument Streaming & Non-Quadratic `StreamingJsonParser`

**Files:**
- Modify: `crates/mehh-ai/src/streaming_json.rs:298-321,456-496,768-854`
- Modify: `crates/mehh-ai/src/anthropic.rs:1680,1761-1786,2538-2625`
- Modify: `crates/mehh-ai/src/openai.rs:1717-1786,2309-2405`
- Modify: `crates/mehh-ai/src/openai_responses.rs:1018,1117-1171,1900-1995`
- Modify: `crates/mehh-ai/src/bedrock.rs:1374,1471-1479,2735-2850`
- Modify: `crates/mehh-ai/src/mistral.rs:1157,1198-1212`

**Evidence:**
- `crates/mehh-ai/src/streaming_json.rs:298-321`: `refresh_snapshot` uses `open.text.len() / 256` cost and deep-clones `frame.container` in `copy_open_path` (`L725-761`) plus deep-compares `next != self.snapshot_cache`.
- `crates/mehh-ai/src/streaming_json.rs:456-496`: `append_string` pushes every chunk into both `open.text` and the live container `Value::String`, doubling string memory even though `StringTarget::Value` never reads `open.text` on `end_string()`.
- All 5 workspace callers of `ToolCallArgumentsStream` (`anthropic.rs`, `openai.rs`, `openai_responses.rs`, `bedrock.rs`, `mistral.rs`) emit `ToolCallDelta { partial: self.output.metadata_clone(), .. }` (empty `content`) and overwrite `tc.arguments`/`tc.arguments_error` via `stream.finish()` at `ToolCallEnd`.
- Downstream consumers (`agent_loop.rs:680`, `rpc/protocol.rs:281,366`) never read `tc.arguments` on `ToolCallDelta`.
- 4 provider unit tests (`anthropic.rs:2538`, `openai.rs:2309`, `openai_responses.rs:1900`, `bedrock.rs:2735`) currently inspect `state.output.content[0]` mid-stream asserting incremental partial `tc.arguments`.

**Consumers:**
- `crates/mehh-ai/src/{anthropic,openai,openai_responses,bedrock,mistral}.rs` (sole 5 callers of `ToolCallArgumentsStream`).
- `crates/mehh-agent/src/agent_loop.rs:680` and `crates/mehh-coding-agent/src/rpc/protocol.rs:281,366` (consume `ToolCallDelta`/`ToolCallEnd`).

**Interfaces:**
- Consumes: None.
- Produces:
  - `ToolCallArgumentsStream::new_deferred() -> Self` (in `crates/mehh-ai/src/streaming_json.rs`)
  - Existing `ToolCallArgumentsStream::new() -> Self` retained with non-quadratic `StreamingJsonParser`.

- [ ] **Step 1: Write failing tests in `crates/mehh-ai/src/streaming_json.rs`**

Add unit tests:
1. `tool_call_arguments_stream_deferred_skips_midstream_parse_and_parses_at_finish`:
   - Stream a 50 KiB JSON object (`{"path":"a.rs","content":"<50KiB>"}`) in 16-byte chunks into `ToolCallArgumentsStream::new_deferred()`.
   - Assert every `append_if_changed(chunk)` returns `None`, `replace_if_changed(...)` returns `None` while buffering, and `finish()` returns `(args, None)` with exact 50 KiB `"content"` and `"path" == "a.rs"`.
2. `tool_call_arguments_stream_deferred_handles_non_prefix_replace_and_enforces_max_bytes`:
   - Feed `{"a":1}` then call `replace_if_changed(r#"{"b":2}"#)` on `ToolCallArgumentsStream::new_deferred()`; assert it returns `None` and `finish()` returns `{"b": 2}` (proving deferred mode is not re-enabled and `self.text`/`self.overflowed` reset cleanly).
   - Feed chunks exceeding `MAX_TOOL_ARGS_BYTES` into `ToolCallArgumentsStream::new_deferred()`; assert `text().len() <= MAX_TOOL_ARGS_BYTES` and `finish()` returns `(empty_map, Some(err))` containing `"exceeded maximum size"`.
3. `streaming_parser_value_string_does_not_duplicate_open_text_and_tracks_closed_weight`:
   - Feed a multi-chunk `{"content":"<64KiB>","path":"a.rs"}` into `StreamingJsonParser` (via `ToolCallArgumentsStream::new()`) and assert `finish()` parses exact fields, incremental snapshots stay valid, and `end_string` accounts for closed string weight (`frame.byte_weight` / `self.path_cost`).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-ai --lib streaming_json`
Expected: FAIL with `no function or associated item named new_deferred found`.

- [ ] **Step 3: Implement `new_deferred()` and optimize `StreamingJsonParser` in `crates/mehh-ai/src/streaming_json.rs`**

1. In `OpenString`, add `value_len: usize`. In `append_string` (`L456-496`), only `open.text.push_str(text)` when `open.target == StringTarget::Key`; for `StringTarget::Value`, increment `open.value_len += text.len()` while still pushing into the container `Value::String`. In `end_string` (`L509`), when `open.target == StringTarget::Value && open.slot.is_some()`, add `let w = open.value_len / 64;` into `frame.byte_weight` and `self.path_cost` on `self.stack.last_mut()` so eager mode stays non-quadratic across subsequent keys in multi-field objects.
2. In `refresh_snapshot` (`L298-321`), compute open string cost as `open_len / 64` (using `open.value_len` for `Value` and `open.text.len()` for `Key`) and **retain** `if next != self.snapshot_cache` (`L314`) so no-op structural/scalar transitions never emit spurious snapshot changes.
3. On `ToolCallArgumentsStream` (`L767-854`), remove `Default` from `#[derive(...)]` and implement manual `impl Default for ToolCallArgumentsStream { fn default() -> Self { Self::new() } }`. Store `parser: Option<StreamingJsonParser>` (`Some(StreamingJsonParser::new())` in `new()`, `None` in `pub fn new_deferred() -> Self`). In `append_if_changed` and `replace_if_changed`, always maintain `self.text` and `self.overflowed` (including non-prefix resets), reset parser only via `if let Some(parser) = self.parser.as_mut() { *parser = StreamingJsonParser::new(); }`, and skip `parser.append` / `update_partial_if_changed` (returning `None`) when `self.parser.is_none()`. `finish(self)` remains identical (single parse via `parse_tool_call_arguments`).

- [ ] **Step 4: Switch all 5 providers to `ToolCallArgumentsStream::new_deferred()` and update the 4 mid-stream partial tests**

1. Replace `ToolCallArgumentsStream::new()` with `ToolCallArgumentsStream::new_deferred()` in:
   - `crates/mehh-ai/src/anthropic.rs:1680`
   - `crates/mehh-ai/src/openai.rs:1755` (also replace `stream.append(&delta)` at `L1757` with `stream.append_if_changed(&delta)` and initialize `tc.arguments` with `Map::new()`)
   - `crates/mehh-ai/src/openai_responses.rs:1018`
   - `crates/mehh-ai/src/bedrock.rs:1374`
   - `crates/mehh-ai/src/mistral.rs:1157`
2. Update the 4 provider tests (`anthropic.rs:2538`, `openai.rs:2309`, `openai_responses.rs:1900`, `bedrock.rs:2735`) to assert the deferred contract: `ToolCallDelta` emits `partial.content.is_empty()` and leaves `tc.arguments` empty mid-stream, while `ToolCallEnd` delivers the complete parsed `tc.arguments` (and `streaming_json.rs` tests cover incremental `ToolCallArgumentsStream::new()`).

- [ ] **Step 5: Verify**

Run: `cargo test -p mehh-ai --lib streaming_json; cargo test -p mehh-ai --lib anthropic; cargo test -p mehh-ai --lib openai; cargo test -p mehh-ai --lib bedrock; cargo test -p mehh-ai --lib mistral; cargo test -p mehh-ai --test provider_contracts; cargo clippy --no-deps -p mehh-ai --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 6: Commit & review gate**

Commit with `perf(mehh-ai): defer tool arg JSON parsing to ToolCallEnd and remove O(N^2) streaming clones`, then run `/requesting-code-review`.

---

### Task 2 (T2 — P1): Gate OpenRouter Historical `reasoning_details` & Stabilize Post-Compaction Cache Breakpoint

**Files:**
- Modify: `crates/mehh-ai/src/openai.rs:443-470,747-815,922-956`

**Evidence:**
- `crates/mehh-ai/src/openai.rs:760`: `thinking_content` is gated by `in_active_turn`, whereas `L767-775` attaches `openrouter_reasoning_details` unconditionally to every historical `Message::Assistant`.
- `crates/mehh-ai/src/openai.rs:929-935`: `leading_sys_cached` collects leading `system|developer` messages into a temporary `Vec` and reverses it, attaching `cache_control` to the *last* leading system message (causing `messages[0]` static system prompt cache miss whenever compaction inserts `messages[1]` `Message::System(summary)`).
- Existing test `batch2_openrouter_cache_host_guard_tool_choice_and_gpt5_tokens` (`L3558-3578`) asserts `messages[0]` gets cached when a mid-turn system message exists later.

**Consumers:**
- Internal to `build_openai_request` (`crates/mehh-ai/src/openai.rs`); wire format affects OpenRouter API requests only.

**Interfaces:**
- Consumes: None.
- Produces: Unchanged `pub fn build_openai_request(model: &Model, context: &Context, options: &StreamOptions) -> serde_json::Value`.

- [ ] **Step 1: Write failing unit tests in `crates/mehh-ai/src/openai.rs`**

Add 3 tests (ensure `AssistantMessage` fixtures set `provider`, `api`, and `model` matching the target `Model` so `transform_messages_cow` does not strip `thinking_signature` as foreign-model content before `build_openai_request` runs):
1. `openrouter_deepseek_omits_historical_reasoning_details_outside_active_turn`:
   - Model `provider: "openrouter"`, `id: "deepseek/deepseek-r1"`.
   - Context: `[User("q1"), Assistant(Thinking{signature: r#"[{"type":"reasoning.text","text":"old"}]"#} + Text("a1")), User("q2"), Assistant(Thinking{signature: r#"[{"type":"reasoning.text","text":"new"}]"#} + ToolCall)]`.
   - Assert historical `messages[1]` has NO `"reasoning_details"`, while active-turn `messages[3]` DOES have `"reasoning_details"`.
2. `openrouter_anthropic_and_gemini3_preserve_historical_reasoning_details_across_turns`:
   - Same 2-turn context with `provider: "openrouter"`, `id: "anthropic/claude-sonnet-4"` and again with `id: "google/gemini-3-pro-preview"`.
   - Assert BOTH `messages[1]` and `messages[3]` retain `"reasoning_details"` for both models.
3. `openrouter_anthropic_compaction_keeps_cache_control_on_static_system_prompt`:
   - Model `provider: "openrouter"`, `id: "anthropic/claude-sonnet-4"`, `CacheRetention::Short`, 1 tool, `system_prompt: Some("static prompt")`, messages: `[System("compaction summary"), User("u1"), Assistant("a1"), User("u2")]`.
   - Assert `messages[0]` (static system prompt) has `cache_control`, `messages[1]` (compaction summary) does NOT steal the static system breakpoint, and total `cache_control` blocks across `tools` + `messages` is `<= 4`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-ai --lib openrouter_deepseek_omits_historical_reasoning_details`
Expected: FAIL (historical `messages[1]` currently includes `reasoning_details` and compaction moves `cache_control` to `messages[1]`).

- [ ] **Step 3: Implement OpenRouter `reasoning_details` gating and leading-system breakpoint fix in `crates/mehh-ai/src/openai.rs`**

1. Compute `let normalized_id = model.id.trim().to_ascii_lowercase();` (`is_openrouter_anthropic = is_openrouter && normalized_id.starts_with("anthropic/")`, `is_openrouter_gemini3 = is_openrouter && normalized_id.starts_with("google/gemini-3")`).
2. At `L767-775`, only extend `openrouter_reasoning_details` when `is_openrouter && (in_active_turn || is_openrouter_anthropic || is_openrouter_gemini3)`.
3. At `L922-935`, replace `.take_while(|m| is_sys_like(m)).collect::<Vec<_>>().into_iter().rev().any(|m| attach_cc(m, cc))` with `.take_while(|m| is_sys_like(m)).any(|m| attach_cc(m, cc))` (zero temporary `Vec`, anchors breakpoint on first non-empty leading system message `messages[0]`) and update the comment at `L922` to `"Cache the first non-empty leading system message..."`.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-ai --lib openai; cargo clippy --no-deps -p mehh-ai --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(mehh-ai): filter historical OpenRouter reasoning_details and anchor static system cache breakpoint`, then run `/requesting-code-review`.

---

### Task 3 (R5 — P1): Reuse `SseParser::raw_buffer`, Add `feed_bytes_into`, and Use `IgnoredAny`

**Files:**
- Modify: `crates/mehh-ai/src/sse.rs:88-241`

**Evidence:**
- `crates/mehh-ai/src/sse.rs:147`: `let mut combined = std::mem::take(&mut self.raw_buffer);` drops the 4096 B heap allocation on every chunk-split SSE line.
- `crates/mehh-ai/src/sse.rs:88`: `feed_bytes` allocates a new `Vec<SseEvent>` on every HTTP chunk.
- `crates/mehh-ai/src/sse.rs:227`: `finish` calls `serde_json::from_str::<serde_json::Value>(trimmed)` solely to detect truncated JSON at EOF, allocating a full JSON DOM tree that is immediately discarded.
- Callers of `SseParser`: 6 providers in `mehh-ai` + `crates/mehh-mcp/src/transport.rs`. Keeping `pub fn feed_bytes(&mut self, chunk: &[u8]) -> Vec<SseEvent>` as a thin wrapper over `feed_bytes_into` preserves 100% API compatibility.

**Consumers:**
- `crates/mehh-ai/src/{anthropic,azure_openai,google,mistral,openai,openai_responses}.rs` and `crates/mehh-mcp/src/transport.rs` (public `feed_bytes` unchanged; Task 4 `sse_driver.rs` will consume `feed_bytes_into`).

**Interfaces:**
- Consumes: None.
- Produces:
  - `pub fn feed_bytes_into(&mut self, chunk: &[u8], out: &mut Vec<SseEvent>)` on `SseParser`
  - `pub fn finish_into(&mut self, out: &mut Vec<SseEvent>)` on `SseParser`

- [ ] **Step 1: Write failing tests in `crates/mehh-ai/src/sse.rs`**

Add 2 tests:
1. `feed_bytes_into_reuses_raw_buffer_and_shrinks_after_large_line`:
   - Feed a 70 KiB split data line in two chunks into `feed_bytes_into(&mut parser, ..., &mut events)`, assert event parsed cleanly, then feed a small normal event and assert `parser.raw_buffer.capacity() <= 4096` (shrunk after > 64 KiB) and `raw_buffer.capacity() >= 1` (retained for small split lines).
2. `finish_into_detects_truncated_json_and_flushes_complete_event`:
   - Test both truncated JSON (`data: {"a":1` -> `has_pending_bytes() == true`) and complete JSON (`data: {"a":1}` -> `has_pending_bytes() == false`).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-ai --lib sse`
Expected: FAIL (`no method named feed_bytes_into` / `finish_into`).

- [ ] **Step 3: Implement `feed_bytes_into`, `finish_into`, buffer reuse, and `IgnoredAny` in `crates/mehh-ai/src/sse.rs`**

1. Add `const RAW_BUFFER_INITIAL_CAP: usize = 4096;` and `const RAW_BUFFER_SHRINK_THRESHOLD: usize = 64 * 1024;`. In `reset_on_overflow()` (`sse.rs:65-72`), also call `self.raw_buffer.shrink_to(RAW_BUFFER_INITIAL_CAP);` so multi-MiB capacity is released after overflow as well.
2. Implement `pub fn feed_bytes_into(&mut self, chunk: &[u8], out: &mut Vec<SseEvent>)`:
   - When `!self.raw_buffer.is_empty()` and a newline is found: `self.raw_buffer.extend_from_slice(raw_segment)`, process the line by borrowing a temporary taken buffer OR splitting borrows so `self.raw_buffer.clear()` preserves capacity (e.g. `let mut line_buf = std::mem::take(&mut self.raw_buffer);` -> process -> `line_buf.clear(); if line_buf.capacity() > RAW_BUFFER_SHRINK_THRESHOLD { line_buf.shrink_to(RAW_BUFFER_INITIAL_CAP); } self.raw_buffer = line_buf;`).
   - Make `pub fn feed_bytes(&mut self, chunk: &[u8]) -> Vec<SseEvent>` allocate `Vec::new()`, call `self.feed_bytes_into(chunk, &mut out)`, and return `out`.
3. Implement `pub fn finish_into(&mut self, out: &mut Vec<SseEvent>)` replacing `serde_json::from_str::<serde_json::Value>(trimmed)` with `serde_json::from_str::<serde::de::IgnoredAny>(trimmed)`. Delegate `finish(&mut self)` to `finish_into`.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-ai --lib sse; cargo clippy --no-deps -p mehh-ai --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(mehh-ai): reuse SseParser raw_buffer, add feed_bytes_into, and validate EOF JSON with IgnoredAny`, then run `/requesting-code-review`.

---

### Task 4 (Q1 — P2): Extract Shared SSE HTTP Stream Driver (`sse_driver.rs`) for Anthropic, OpenAI & OpenAI Responses

**Files:**
- Create: `crates/mehh-ai/src/sse_driver.rs`
- Modify: `crates/mehh-ai/src/lib.rs` (declare `mod sse_driver;`)
- Modify: `crates/mehh-ai/src/stream.rs:45-52` (add `send_drain`)
- Modify: `crates/mehh-ai/src/anthropic.rs:35-271`
- Modify: `crates/mehh-ai/src/openai.rs:83-298`
- Modify: `crates/mehh-ai/src/openai_responses.rs:62-277`

**Evidence:**
- `anthropic.rs:172-268`, `openai.rs:206-295`, and `openai_responses.rs:185-274` duplicate ~95–150 lines each of identical `SseParser`, `tokio::select!`, `DEFAULT_STREAM_CHUNK_TIMEOUT`, overflow handling, `drain_stream_for_keepalive`, EOF validation, and error redaction.
- **Guardrail (`crates/mehh-cli/tests/anti_drift_guardrails.rs:2193-2247`)**: `all_llm_providers_enforce_security_session_wiring_and_contract_tests` strictly requires **every** file with `impl LlmProvider` to directly contain `validate_provider_url(`. Therefore each provider MUST still invoke `validate_provider_url(&url)` in its own file before passing the validated URL to `run_sse_http_stream`.
- `.agents/wiring_manifest.json` lists files containing `impl LlmProvider`; `sse_driver.rs` has NO `impl LlmProvider` so manifest stays unchanged.

**Consumers:**
- Internal `pub(crate)` driver used by `anthropic.rs`, `openai.rs`, and `openai_responses.rs`.

**Interfaces:**
- Consumes: `SseParser::{feed_bytes_into, finish_into, has_overflowed, has_pending_bytes}` (Task 3).
- Produces:
  - `AssistantEventSender::send_drain(&self, events: &mut Vec<AssistantMessageEvent>) -> bool` in `crates/mehh-ai/src/stream.rs` (drains `events.drain(..)` preserving `Vec` capacity)
  - `pub(crate) trait SseStreamStateDriver: Send` with methods:
    - `fn process_sse_event(&mut self, ev: &SseEvent, out: &mut Vec<AssistantMessageEvent>);`
    - `fn mark_error(&mut self, msg: String);`
    - `fn mark_aborted(&mut self, msg: &str);`
    - `fn finish_into(&mut self, out: &mut Vec<AssistantMessageEvent>);`
    - `fn is_done(&self) -> bool;`
    - `fn received_terminal(&self) -> bool;`
    - `fn premature_eof_message(&self) -> &'static str;`
  - `pub(crate) struct SseStreamRequest<'a> { pub url: String, pub headers: reqwest::header::HeaderMap, pub body: bytes::Bytes, pub secret_values: &'a [String], pub model: &'a Model }`
  - `pub(crate) async fn run_sse_http_stream<D: SseStreamStateDriver>(client: &reqwest::Client, req: SseStreamRequest<'_>, state: &mut D, sender: crate::stream::AssistantEventSender, cancel: CancellationToken)` (passes `sender` by value so `drop(sender)` runs immediately before `drain_stream_for_keepalive`)

- [ ] **Step 1: Write unit tests for `sse_driver.rs` covering cancel, overflow, premature EOF, and normal completion**

Add tests inside `crates/mehh-ai/src/sse_driver.rs` using a mock `SseStreamStateDriver` and `futures::stream::iter(...)` driving `drive_sse_byte_stream` (deterministic, zero Windows ephemeral-port/firewall flakes):
1. `sse_driver_reuses_buffers_and_completes_on_terminal_event`
2. `sse_driver_marks_premature_eof_when_no_terminal_event`
3. `sse_driver_marks_aborted_on_cancel`

- [ ] **Step 2: Implement `AssistantEventSender::send_drain` (`stream.rs`) and `crates/mehh-ai/src/sse_driver.rs` (declared in `lib.rs`)**

Implement `send_drain` on `AssistantEventSender`, `SseStreamStateDriver`, `drive_sse_byte_stream` (keeping `let mut events = Vec::new(); let mut batch = Vec::new();` outside the `loop`, calling `events.clear()` before every `sse_parser.feed_bytes_into(&bytes, &mut events)` and `sse_parser.finish_into(&mut events)`, sending via `sender.send_drain(&mut batch).await`, and calling `drop(sender)` immediately before `drain_stream_for_keepalive(&mut byte_stream).await`), and `run_sse_http_stream` (using `send_with_retry_with_secrets`, `retry_failure_event(failure, req.model)`, `DEFAULT_STREAM_CHUNK_TIMEOUT`, `redact_error_body_with_limit`).

- [ ] **Step 3: Refactor `anthropic.rs`, `openai.rs`, and `openai_responses.rs` to implement `SseStreamStateDriver` and delegate to `run_sse_http_stream`**

- Keep `validate_provider_url(&url)` called directly inside each of the 3 provider files!
- Preserve exact premature EOF messages:
  - Anthropic: `"Stream ended prematurely before Anthropic message_stop"`
  - OpenAI Completions: `"Stream ended prematurely without completion marker"`
  - OpenAI Responses: `"Stream ended prematurely before OpenAI Responses completion"`

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-ai --lib; cargo test -p mehh-ai --test provider_contracts; cargo test -p mehh-cli --test anti_drift_guardrails all_llm_providers; cargo clippy --no-deps -p mehh-ai --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `refactor(mehh-ai): unify SSE HTTP streaming loop in sse_driver`, then run `/requesting-code-review`.

---

### Task 5 (Q3 — P2): Unify `Usage::saturating_add_assign` & OpenAI Tool Error Formatting

**Files:**
- Modify: `crates/mehh-ai/src/types.rs:181-206`
- Modify: `crates/mehh-codemode/src/tool.rs:172-184,368`
- Modify: `crates/mehh-coding-agent/src/subagent/runner.rs:216-227,922,937,950,1133`
- Modify: `crates/mehh-coding-agent/src/subagent/mod.rs:24,784,795`
- Modify: `crates/mehh-ai/src/openai.rs:848-868`
- Modify: `crates/mehh-ai/src/openai_responses.rs:508-578`
- Modify: `crates/mehh-ai/src/mistral.rs:385-394`

**Evidence:**
- `crates/mehh-ai/src/types.rs:181-206`: `Usage` has `calculate_cost` only; no addition method.
- `crates/mehh-coding-agent/src/subagent/runner.rs:216-227`: `accumulate_usage` uses unchecked `+=` on `u64` fields (debug-build overflow panic risk); 6 callers across `runner.rs` (4) and `subagent/mod.rs` (2).
- `crates/mehh-codemode/src/tool.rs:172-184`: duplicate `accumulate_usage` using `saturating_add` (1 caller at `L368`).
- `openai.rs:848-868`, `openai_responses.rs:508-578` (2 copies), and `mistral.rs:385-394` duplicate the exact `is_error` tool-result text prefixing (`"Error: tool execution failed"`, `"No result provided"`, `"Error:"`, `"[Error]"`).

**Consumers:**
- `mehh-codemode` (`tool.rs`) and `mehh-coding-agent` (`subagent/{mod,runner}.rs`) consume `mehh_ai::Usage::saturating_add_assign`.
- `openai.rs`, `openai_responses.rs`, and `mistral.rs` consume `pub(crate) fn format_openai_tool_error_text(text: String) -> String`.

**Interfaces:**
- Consumes: None.
- Produces:
  - `impl Usage { pub fn saturating_add_assign(&mut self, other: &Usage) }` in `crates/mehh-ai/src/types.rs`
  - `pub(crate) fn format_openai_tool_error_text(text: String) -> String` in `crates/mehh-ai/src/openai.rs` (reused by `openai_responses.rs` and `mistral.rs`)

- [ ] **Step 1: Write failing unit tests**

1. In `crates/mehh-ai/src/types.rs`: `usage_saturating_add_assign_saturates_u64_and_sums_cost` — add `u64::MAX - 5` + `10` across all 5 `u64` fields and assert saturation to `u64::MAX` plus exact `UsageCost` summation.
2. In `crates/mehh-ai/src/openai.rs`: `format_openai_tool_error_text_preserves_existing_markers_and_defaults_empty` — assert `""`/`"   "` -> `"Error: tool execution failed"`, `"No result provided"` -> unchanged, `"Error: boom"` -> unchanged, `"[Error] boom"` -> unchanged, `"disk full"` -> `"Error: disk full"`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-ai --lib usage_saturating_add_assign`
Expected: FAIL (`no method named saturating_add_assign`).

- [ ] **Step 3: Implement `Usage::saturating_add_assign` and `format_openai_tool_error_text`, and remove all duplicate helpers**

1. Add `Usage::saturating_add_assign(&mut self, other: &Usage)` in `crates/mehh-ai/src/types.rs` (using `saturating_add` on all 5 `u64` fields and adding `other.cost.{input,output,cache_read,cache_write,total}` when `is_finite()` so corrupt `NaN`/`Inf` values cannot poison cumulative totals).
2. Delete `accumulate_usage` from `crates/mehh-codemode/src/tool.rs` (`L172-184`) and replace call at `L368` with `mehh_ai::lock_recover(&exec_usage).get_or_insert_with(mehh_ai::Usage::default).saturating_add_assign(u)`.
3. Delete `accumulate_usage` from `crates/mehh-coding-agent/src/subagent/runner.rs` (`L216-227`) and import in `subagent/mod.rs:24`; replace all 6 calls with `total.saturating_add_assign(u)`.
4. Add `pub(crate) fn format_openai_tool_error_text(text: String) -> String` in `crates/mehh-ai/src/openai.rs` and call it from `openai.rs:858-867`, `openai_responses.rs:513-576`, and `mistral.rs:385-394`.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-ai --lib; cargo test -p mehh-codemode --lib; cargo test -p mehh-coding-agent --lib subagent; cargo clippy --no-deps -p mehh-ai -p mehh-codemode -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `refactor(mehh-ai): add Usage::saturating_add_assign and unify OpenAI tool error formatting`, then run `/requesting-code-review`.

---

### Task 6 (R2 + Q4-`agent_loop.rs` — P1): Zero-Clone `LlmProvider::stream_borrowed`, Tool Index Map & `.expect()` Removal

**Files:**
- Modify: `crates/mehh-ai/src/types.rs:421-429` (add `ContextRef<'a>`)
- Modify: `crates/mehh-ai/src/stream.rs:107-115` (add default `stream_borrowed` on `LlmProvider`)
- Modify: `crates/mehh-ai/src/{anthropic,openai,openai_responses,azure_openai,bedrock,google,mistral}.rs` (override `stream_borrowed` using `ContextRef<'_>` + `transform_messages_cow`)
- Modify: `crates/mehh-agent/src/agent_loop.rs:609-746,850-1325`

**Evidence:**
- `crates/mehh-agent/src/agent_loop.rs:641-649`: `stream_assistant_response` clones full `messages.to_vec()`, `config.system_prompt.clone()`, and `static_tool_defs` on every LLM turn solely to pass `&Context` into `provider.stream(...)`.
- `crates/mehh-ai/src/transform_messages.rs:300`: `transform_messages_cow` already accepts `&[Message]` with zero-clone fast path.
- 21 `LlmProvider` impls exist (8 in `mehh-ai`, 13 in test suites) and 82 `Context { ... }` literals exist across 13 files; adding a default trait method `stream_borrowed` leaves all 13 test impls, `FauxProvider`, and all 82 `Context` literals 100% intact.
- `crates/mehh-agent/src/agent_loop.rs:952` and `L1046`: the only 2 production `.expect()` calls in `agent_loop.rs` (`agent_ctx.clone().expect(...)` and `agent_ctx.expect(...)`), plus unnecessary `tools.to_vec()` clone when only one hook is registered.
- `is_tool_sequential` (`L1231-1236`) and `execute_single_tool` do linear scans over `tools`.

**Consumers:**
- All 7 real HTTP providers in `crates/mehh-ai/src/` override `stream_borrowed`; all 13 test `LlmProvider` impls and `FauxProvider` inherit the default method.
- `agent_loop.rs::stream_assistant_response` calls `provider.stream_borrowed(...)`.

**Interfaces:**
- Consumes: `transform_messages_cow` (`crates/mehh-ai/src/transform_messages.rs:300`).
- Produces:
  - `#[derive(Debug, Clone, Copy, Default)] pub struct ContextRef<'a> { pub system_prompt: Option<&'a str>, pub messages: &'a [Message], pub tools: Option<&'a [ToolDefinition]> }` with `pub fn to_owned_context(&self) -> Context` and `impl<'a> From<&'a Context> for ContextRef<'a>` (`Copy` is required because `anthropic.rs:53-64` reads `context.tools` after building the request)
  - `LlmProvider::stream_borrowed(&self, model: &Model, context: ContextRef<'_>, options: &StreamOptions, cancel: CancellationToken) -> AssistantEventStream` (default impl calls `self.stream(model, &context.to_owned_context(), options, cancel)`)

- [ ] **Step 1: Write failing tests in `crates/mehh-ai/src/stream.rs` and `crates/mehh-agent/src/agent_loop.rs`**

1. In `crates/mehh-ai/src/stream.rs` (or `lib.rs` tests): `stream_borrowed_default_delegates_to_stream_with_identical_context` — verify a minimal `impl LlmProvider` implementing only `stream()` receives exact `system_prompt`, `messages`, and `tools` when invoked via `stream_borrowed()`.
2. In `crates/mehh-ai/src/openai.rs`, `anthropic.rs`, `openai_responses.rs`: assert `build_*_request_ref(model, ContextRef::from(&ctx), opts) == build_*_request(model, &ctx, opts)`.
3. In `crates/mehh-agent/src/agent_loop.rs`: `execute_tool_calls_with_over_16_tools_dispatches_and_respects_sequential_barrier` — register 24 tools (mix of Parallel and Sequential) and verify both hooks (`before_tool_call`, `after_tool_call`, and each alone) run without `.expect()` panics and dispatch all tools cleanly.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-ai --lib stream_borrowed_default`
Expected: FAIL (`no method named stream_borrowed`).

- [ ] **Step 3: Add `ContextRef<'a>` and `LlmProvider::stream_borrowed` in `mehh-ai`, and implement borrowed request builders across the 7 HTTP providers**

1. Add `#[derive(Debug, Clone, Copy, Default)] pub struct ContextRef<'a>` in `crates/mehh-ai/src/types.rs` and `fn stream_borrowed(...)` with default impl in `crates/mehh-ai/src/stream.rs`.
2. Factor `pub(crate) fn build_*_request_ref(model: &Model, context: ContextRef<'_>, options: &StreamOptions) -> serde_json::Value` in the 6 providers that build their own payloads (`anthropic.rs`, `openai.rs`, `openai_responses.rs`, `bedrock.rs`, `google.rs`, `mistral.rs`), have existing `pub fn build_*_request(model, context: &Context, options)` delegate to `build_*_request_ref(model, ContextRef::from(context), options)`, have `azure_openai.rs` reuse `crate::openai_responses::build_openai_responses_request_ref`, and in all 7 real HTTP providers override `stream_borrowed` (with `fn stream(...)` delegating to `self.stream_borrowed(model, ContextRef::from(context), options, cancel)`) while keeping `validate_provider_url(` directly inside each provider file.

- [ ] **Step 4: Update `crates/mehh-agent/src/agent_loop.rs`**

1. In `stream_assistant_response` (`L641-660`): construct `ContextRef { system_prompt: config.system_prompt.as_deref(), messages, tools: tool_defs_slice }` (using `static_tool_defs` slice directly when `!tools_overridden` and dynamic tools are empty) and call `provider.stream_borrowed(model, ctx_ref, &stream_opts, cancel)`.
2. In `execute_tool_calls`: when `tools.len() > 16`, build `HashMap<&str, usize>` once per batch using `map.entry(t.name()).or_insert(idx)` (preserving first-match semantics on duplicate tool names), pass `Option<&HashMap<&str, usize>>` into `is_tool_sequential` and `execute_single_tool` for $O(1)$ lookup, and check `static_tool_defs.and_then(|defs| defs.get(tool_idx)).filter(|d| d.name == tool.name())` (`L909`) before linear fallback.
3. In `execute_single_tool` (`L869-1070`): replace `agent_ctx.clone().expect(...)` (`L952`) and `agent_ctx.expect(...)` (`L1046`) with safe `make_agent_context` construction (only cloning `tools.to_vec()` once if only one hook exists, or reusing cleanly without any `.expect()`).

- [ ] **Step 5: Verify**

Run: `cargo test -p mehh-ai --lib; cargo test -p mehh-ai --test provider_contracts; cargo test -p mehh-agent --lib; cargo test -p mehh-cli --test anti_drift_guardrails; cargo test -p mehh-cli --test workspace_guardrails; cargo clippy --no-deps -p mehh-ai -p mehh-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings, zero production `.expect(` in `agent_loop.rs`.

- [ ] **Step 6: Commit & review gate**

Commit with `perf(mehh-agent): add zero-clone LlmProvider::stream_borrowed, O(1) tool lookup, and remove agent_loop expects`, then run `/requesting-code-review`.
