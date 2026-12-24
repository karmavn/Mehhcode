# mehh-ai Full Audit Fixes Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix all verified Critical (2), Important (28), and co-located low-risk Minor findings from the 5-subagent `mehh-ai` audit without breaking public APIs or adding dependencies.

**Architecture:** Apply surgical in-place fixes in strict sequential order (**Wave 1: Tasks 1 → 4** for security/DoS/regression; **Wave 2: Tasks 5 → 6** for reliability/correctness/drift; **Task 7** for full verification + independent sign-off), pairing every defect with a regression test. Note: Task 1 runs **after** Task 2 (or uses `pub(crate) fn percent_decode_ascii` introduced in Task 2), Task 5 runs **after** Task 3, and Task 6 runs **after** Task 2 (shared `stream.rs`).

**Tech Stack:** Rust (edition 2021), Tokio, `reqwest`, `serde_json`, `regex`.

**Spec:** [2026-12-24-mehh-ai-audit-fixes-design.md](file:///d:/Mehhcode/docs/superpowers/specs/2026-12-24-mehh-ai-audit-fixes-design.md)

## Global Constraints
- No new `Cargo.toml` dependencies (`libc`, `tempfile`, etc.; for temp-dir tests use `std::env::temp_dir()` + pid/nanos + cleanup).
- Do not touch unrelated dirty files outside `crates/mehh-ai/` (except `crates/mehh-cli/tests/anti_drift_guardrails.rs:2235` in Task 2 if `MAX_ERROR_BODY_CHARS` moves out of `sse_driver.rs`).
- Follow `d:\Mehhcode\AGENTS.md` and `d:\Mehhcode\.agents\rules\mehh-ai.md` (`http_safety.rs` leaf, `Stop -> ToolUse` unless `saw_stop_sequence`, `insert_custom_headers_protected`, `has_overflowed()` before `replace`, `ENV_MUTEX` + `EnvVarGuard`).
- Do not break `lib.rs` `pub use *`, `faux`, or `openai_chat_completions_url` (explicit exception: deleting dead `split_error_tool_result_images_cow`, approved in Spec line `22`); do not alias `openai-codex` / `openai-chatgpt` to `OPENAI_API_KEY` in `env_api_key_name`.
- Final guardrail run: standalone `run_command` for `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts`.

## Review Focus
1. `validation.rs`: `oneOf` with valid branch + uncompilable `pattern` in sibling branch must fail closed cleanly (note: if branches 1 and 2 match before branch 3's fatal error, early break at `match_count >= 2` intentionally returns `Mismatch` to bound DoS); a non-budget property name containing `"Schema validation depth exceeded maximum"` must not abort `anyOf`/`oneOf`.
2. `sse_driver.rs` + `http_safety.rs`: URL with `/` or `\` inside password (`http://user:my/pass@127.0.0.1/v1`), `;api_key=opaque`, or `%3Bapi_key%3Dopaque` matrix param must never leak raw credentials in error text (while keeping `[::1/foo/@bar` behavior intact).
3. `openai.rs` + `openai_responses.rs`: Streaming a `refusal` delta followed by cancel/timeout/EOF/overflow must preserve the fatal `error_message` instead of overwriting it with `refusal_buffer`.
4. `types.rs` + `anthropic.rs`: `ModelCost { input: 1e308 }` with large `cache_write_1h` (e.g. `1_000_000`, overflowing to `Inf`), `5e307` terms summing to `Inf`, negative rates, or `usage.input = 0` with `f64::INFINITY` must produce finite non-negative `0.0` totals, never `NaN`/`Inf` (whereas `1e308 / 1e6 * 2.0 * 1.0 = 2e302` stays finite).
5. `unicode.rs`: `resolve_path_components(path, true, true)` where `symlink_metadata` succeeds and `canonicalize` fails (e.g., restricted dir or dangling NTFS junction) must return `Err`, not an uncanonicalized path.

---

### Execution Order
**Wave 1:** Task 2 → Task 1 → Task 3 → Task 4  
**Wave 2:** Task 5 → Task 6  
**Sign-Off:** Task 7

---

### Task 2 (Wave 1, Step 1): `http_safety.rs`, `sse_driver.rs`, `sse.rs`, `stream.rs` & guardrail check
**Files:**
- Modify: `crates/mehh-ai/src/http_safety.rs`
- Modify: `crates/mehh-ai/src/sse_driver.rs`
- Modify: `crates/mehh-ai/src/sse.rs`
- Modify: `crates/mehh-ai/src/stream.rs`
- Modify: `crates/mehh-cli/tests/anti_drift_guardrails.rs` (only line `2235` if `MAX_ERROR_BODY_CHARS` check moves to `stream.rs::redact_stream_error`)

**Interfaces:**
- `http_safety.rs`: promote `percent_decode_ascii` (`line 686`) to `pub(crate)` (consumed by Task 1).
- `stream.rs`: add `pub(crate) async fn closed(&self)` and `pub(crate) async fn send_drain_cancellable(&self, events: &mut Vec<AssistantMessageEvent>, cancel: &CancellationToken) -> bool` on `AssistantEventSender` (drains synchronously via `try_push` first, returning `false` on `Closed`; only when `try_push` returns `Full(ev)` returns `false` if `cancel.is_cancelled()` or races `cancel.cancelled()` against `send(ev)` — so already-cancelled tokens still deliver `Error(Aborted)` on non-full channels!). Compose chained callbacks in `AssistantEventStream::on_terminal`.
- `sse_driver.rs`: update `collect_request_secrets(raw_url: &str, api_key: Option<&str>, model: &Model, options: &StreamOptions) -> Vec<String>`; thread `cancel: &CancellationToken` into `finish_cleared_and_send` and all 5 call sites (`lines 285, 297, 325, 333, 344`).

- [ ] **Step 1: Add failing tests** for: `sanitize_url_for_error` with `/` or `\` in password (`http://user:my/pass@127.0.0.1/v1`), `;api_key=opaque`, and `%3Bapi_key%3Dopaque` (keeping `[::1/foo/@bar` test green); `collect_request_secrets` collecting raw & decoded query/matrix/userinfo secrets from both parsed and unparseable URLs (skipping degenerate values `< 4` chars so `?auth=1` does not over-redact); dropped `AssistantEventStream` aborting `send_with_retry_with_secrets` and idle `byte_stream.next()` promptly without `drain_stream_for_keepalive`; `cancel` preempting all 3 `send_drain` sites on a full channel while **preserving** `Error(Aborted)` on an already-cancelled token with space (`sse_driver_marks_aborted_on_cancel`); chained `.on_terminal(cb1).on_terminal(cb2)`; `sse.rs` `event:` replacement (including split `tail` near `max_buffer_bytes`) and `current_data` shrinking on `reset_on_overflow`.
- [ ] **Step 2: Run** `cargo test -p mehh-ai --lib http_safety::tests sse_driver::tests sse::tests stream::tests` — verify failures.
- [ ] **Step 3: Implement**
  - `http_safety.rs`: promote `percent_decode_ascii` to `pub(crate)`; extract a shared raw+decoded matrix-param scrubber (`;`, `%3B`/`%3D`, mixed `;k%3Dv`) reusing `percent_decode_ascii` + `query_pair_is_sensitive` for both `url_contains_potential_secret` and `sanitize_url_for_error` (both parsed and fallback paths). In `sanitize_url_for_error`: (a) on `Ok(url)`, scrub `username()`/`password()` via `Url` setters and keep legitimate `@` in paths like `https://example.com/users/@alice` intact (do NOT strip across `/` on `Ok(Url)` because `user/pass@host` without `:` is indistinguishable from `@` in path); (b) on `Err` fallback, if `rest` starts with `[` without a closing `]` before the first `/`/`\`, do NOT strip across `/` as userinfo (preserves `[::1/foo/@bar`); otherwise strip through the last `@` before `?`/`#` when the post-`@` segment looks like a host/IP/port (covering `http://user:my/pass@127.0.0.1/v1` and `user:my\pass@127.0.0.1/v1`, with a negative test asserting `https://example.com/users/@alice` stays intact).
  - `stream.rs`: add `closed()`, `send_drain_cancellable`, and compose `on_terminal` callbacks (`prev(msg, complete); f(msg, complete);`).
  - `sse_driver.rs`: extend `collect_request_secrets` for raw & decoded values from parsed & unparseable `raw_url` (userinfo, query, matrix params with `val.len() >= 4` or token-shaped); remove redundant pre-redaction at `sse_driver.rs:320-324` (pass `e.into_error_message()` directly to `state.mark_error`, drop unused `redact_error_body_with_limit`/`MAX_ERROR_BODY_CHARS` imports at lines `10, 12` and now-unused `secret_values` param from `drive_sse_byte_stream*`, update all 8 test call sites at `544, 575, 598, 627, 654, 686, 709, 739`, and update `anti_drift_guardrails.rs:2235` to verify `MAX_ERROR_BODY_CHARS` in `stream.rs::redact_stream_error` instead of `sse_driver.rs`); race `sender.closed()` against `send_with_retry_with_secrets` (`lines 199-210`) and idle `byte_stream.next()` (`lines 288-293`, returning without `drain_stream_for_keepalive`); route all 3 `send_drain` sites (`lines 260, 307, 366`) through `send_drain_cancellable` threading `cancel` into `finish_cleared_and_send` (all 5 call sites `285, 297, 325, 333, 344`).
  - `sse.rs`: replace `current_data.clear()` with `current_data = String::new()` on `reset_on_overflow`; fix `event:` replacement check at line `318` plus `feed_bytes_into` pre-checks (`lines 128-134, 141-147`) and `tail` pre-check (`lines 179-186`) — exclude `current_event.len()` **only** when the candidate line starts with `b"event:"` / `b"event"` (accounting for the prefix length), keeping `data:` strictly checked against `buffered_bytes()`; remove all three dead `\r` checks (`136, 152-154, 210-212`).
- [ ] **Step 4: Run** `cargo test -p mehh-ai --lib http_safety::tests sse_driver::tests sse::tests stream::tests` — expect PASS.

---

### Task 1 (Wave 1, Step 2): `validation.rs` DoS, `$ref`, Schema Completeness & Redaction
**Files:**
- Modify: `crates/mehh-ai/src/validation.rs`

**Interfaces:**
- Consumes: `crate::http_safety::percent_decode_ascii` (promoted `pub(crate)` in Task 2), `crate::retry::{MAX_ERROR_BODY_BYTES, redact_error_body_with_limit}`, `crate::truncate_utf8_with_ellipsis`.
- Produces: internal `enum ValidationError { Fatal(String), Mismatch(String) }`, `fn cmp_json_numbers(a: &Value, b: &Value) -> Option<std::cmp::Ordering>`, `fn resolve_local_ref<'a>(root: &'a Value, schema: &'a Value) -> Result<Vec<&'a Value>, String>`, and updated `fn coerce_value_depth(...) -> Result<(), ValidationError>` (and `coerce_value` propagating `Result<(), ValidationError>`).
- Constant: `const MAX_SCHEMA_STEPS: usize = 16_384;` (shared across coercion + validation without capping typical large flat arrays at ~2k items).

- [ ] **Step 1: Add failing tests** covering: depth-16 4-way `$defs` `oneOf` DAG budget exhaustion; RFC 6901 `~1`/`~0`, invalid `~2`/trailing `~`, `#` vs `#/`, non-string `$ref`, non-`#` `$ref`, `#foo` (missing `/`), nested, unresolved, and 2-hop cycle `$ref` failing closed; `$ref` sibling keywords (preserving `additionalProperties: false` scoping per schema object); root `type`/`const`/`enum`; `prefixItems` + `items: false`; `patternProperties` (including invalid regex fail-closed) + `additionalProperties: false`; empty `anyOf: []` / `oneOf: []`; `not`, `uniqueItems` (canonical numeric equality), `multipleOf` (non-positive/non-finite divisor, non-number, `0.3 % 0.1`, `1e308 / 0.1`, `> 2^53`), `minProperties`, `maxProperties`; invalid/lookahead/oversized `pattern` failing closed (updating `validate_tool_arguments_handles_oversized_pattern_regex_safely`); `> 2^53` integer checks (`9007199254740992` vs `9007199254740993`) + nested `[1]` vs `[1.0]`; bounded/redacted mismatch errors (preserving truncate-last so multi-segment tokens like `SG.<16>.<16>` / JWT never leak a prefix, while keeping error path/header visible); `schema_allows_null` (`enum: [..., null]`, `Bool(true)`, `{ "allOf": [] }` allowing `null`, `{ "type": "string", "allOf": [] }` rejecting `null`, depth 10 with `MAX_SCHEMA_DEPTH = 16`); float `2.0` on `minLength`/`maxLength`/`minItems`/`maxItems`; unknown `type: "int"` failing closed; property name `"Schema validation depth exceeded maximum"` inside `anyOf`.
- [ ] **Step 2: Run** `cargo test -p mehh-ai --lib validation::tests` — verify new tests fail.
- [ ] **Step 3: Implement**
  - Thread one shared `steps_remaining: &mut usize` (`MAX_SCHEMA_STEPS = 16_384`) through `coerce_value_depth -> Result<(), ValidationError>` and `validate_schema_depth -> Result<(), ValidationError>`; propagate `ValidationError::Fatal` without `.is_ok()` swallowing or substring matching; break out of `oneOf` at `match_count >= 2` (returns `Mismatch`).
  - RFC 6901 resolution order: reject non-string / non-`#` / `#foo` (missing `/`) `$ref`; strip `#` -> `http_safety::percent_decode_ascii` (`plus_as_space = false`) -> split `/` -> unescape `~1` before `~0` (reject `~2`/trailing `~`, distinguish `#` vs `#/`, strict array indices); detect cycles via `*const Value` visited vec (not raw `ref_str`); split node validation from `$ref` resolution so iterating `Vec<&Value>` never recurses infinitely; reuse across `validate_schema_depth`, `coerce_value_depth`, and `schema_allows_null` while keeping `additionalProperties: false` scoped per schema object.
  - Delegate root validation to `validate_schema_depth`, passing raw `&tool.parameters` as both `root_schema` and `schema` into `coerce_value_depth` (so root `$ref` siblings aren't dropped) while preserving root coercion and optional-`null` acceptance (`validation.rs:902-921`).
  - Add `prefixItems` (applying `items`, including `items: false`, only to indices `>= prefixItems.len()`) and `patternProperties` (fail-closed regex; exclude pattern-matched keys inside `check_additional_properties` at `lines 178-221`) in **both** `validate_schema_depth` and `coerce_value_depth`; remove `if !variants.is_empty()` guards on `anyOf`/`oneOf`; add `not`, `uniqueItems` (canonical numeric equality via `cmp_json_numbers`), `multipleOf` (reject non-positive/non-finite/non-number divisor, exact integer modulo, finite float overflow guard for `1e308 / 0.1`, epsilon check for `0.3 % 0.1`), `minProperties`/`maxProperties`, `cmp_json_numbers`, fail-closed `pattern` (releasing `PATTERN_REGEX_CACHE` mutex before compiling).
  - Error formatting (truncate-last invariant): if a raw value/enum string exceeds `MAX_ERROR_BODY_BYTES`, cap on a UTF-8 char boundary at `MAX_ERROR_BODY_BYTES` first; run `retry::redact_error_body_with_limit(&raw, &[], snippet_cap)` (never truncate to short snippet *before* redacting!); format path/header separately so giant values never push out the error header.
  - Fix `schema_allows_null` (`lines 58-87`: use `MAX_SCHEMA_DEPTH = 16`, handle `enum: [..., null]`, `Value::Bool(true)`, return `false` on `resolve_local_ref` `Err`, and treat `allOf: []` as allowing `null` only when no sibling constraint forbids `null`), `validate_type` (change **both** `_ => true` arms at `lines 706` and `715` to `false`), and integer-valued float bounds.
- [ ] **Step 4: Run** `cargo test -p mehh-ai --lib validation::tests` — expect PASS.

---

### Task 3 (Wave 1, Step 3): `openai.rs` & `openai_responses.rs` Regressions + Index Safety
**Files:**
- Modify: `crates/mehh-ai/src/openai.rs`
- Modify: `crates/mehh-ai/src/openai_responses.rs`

- [ ] **Step 1: Add failing tests** for: refusal delta followed by cancel/timeout/EOF preserving the fatal `error_message`; `usize::MAX` index followed by omitted index not panicking or colliding with slot `0`; `event: error\ndata:\n\n` terminating with non-empty default error (`"OpenAI API error"` / `"OpenAI Responses error"`, never `Some("")`).
- [ ] **Step 2: Run** `cargo test -p mehh-ai --lib openai::tests openai_responses::tests` — verify failures.
- [ ] **Step 3: Implement**
  - In both `finish_into_inner` functions, always clear/take `self.refusal_buffer`, and only overwrite `error_message` with it when `!self.output.stop_reason.is_terminal_failure() || self.output.stop_reason == StopReason::Refusal`.
  - Replace unchecked `m + 1` / `last_idx + 1` (`openai.rs:1415, 1428`, `openai_responses.rs:765`) with `checked_add(1)` falling back to the first unused index.
  - When `event_name == Some("error")` and `trimmed.is_empty()`, set `self.received_terminal = true`, call `self.mark_error("OpenAI API error")` / `self.mark_error("OpenAI Responses error")`, and call `self.finish_into_inner(out)` (do NOT fall through into `serde_json::from_str("")` producing `trimmed.to_string() == ""`).
- [ ] **Step 4: Run** `cargo test -p mehh-ai --lib openai::tests openai_responses::tests` — expect PASS.

---

### Task 4 (Wave 1, Step 4): `unicode.rs` & `oauth.rs` Ownership Swap + Fail-Closed Canonicalize
**Files:**
- Modify: `crates/mehh-ai/src/unicode.rs`
- Modify: `crates/mehh-ai/src/oauth.rs` (move `strip_win_verbatim_path` to `unicode.rs` and `pub use crate::unicode::strip_win_verbatim_path;`)

- [ ] **Step 1: Add failing tests** for: `truncate_utf8_with_ellipsis` with `max_bytes < 3` (returning `<= max_bytes`, vs `"..."` at `== 3`); `truncate_chars_with_suffix` with `max_chars < suffix.chars().count()` (hard-cutting `s` to `max_chars`, matching `truncate_with_ellipsis`); `strip_ansi_control_and_bidi` with `\x1b%G`, `\x1b-A`, `\x1b.A`, `\x1b/A`; `resolve_path_components` returning `Err` when `fail_closed == true` and `canonicalize` fails after `symlink_metadata` succeeds (using `std::env::temp_dir()` + pid/nanos + cleanup, using a restricted-ACL dir or non-symlink unreadable path where supported — note dangling NTFS junctions report `is_symlink() == true` and enter line `346` instead of `373`).
- [ ] **Step 2: Run** `cargo test -p mehh-ai --lib unicode::tests` — verify failures.
- [ ] **Step 3: Implement** fail-closed `canonicalize` error propagation in `resolve_path_components` at **both** `RootDir` (`line 334`) and `Normal` (`line 373`), cap-safe guards (`max_bytes < 3` and `max_chars < suffix.chars().count()`), ISO-2022 `'-' | '.' | '/' | '%'` designators, and relocate `strip_win_verbatim_path` into `unicode.rs` (re-exported by `oauth.rs`).
- [ ] **Step 4: Run** `cargo test -p mehh-ai --lib unicode::tests oauth::tests` — expect PASS.

---

### Task 5 (Wave 2, Step 1 — strictly after Task 3): `types.rs`, `anthropic.rs`, `catalog.rs`, `model_discovery.rs`, `openai.rs` & `openai_responses.rs`
**Files:**
- Modify: `crates/mehh-ai/src/types.rs`
- Modify: `crates/mehh-ai/src/anthropic.rs`
- Modify: `crates/mehh-ai/src/catalog.rs`
- Modify: `crates/mehh-ai/src/model_discovery.rs`
- Modify: `crates/mehh-ai/src/openai.rs`
- Modify: `crates/mehh-ai/src/openai_responses.rs`

**Interfaces:**
- `types.rs`: add `pub(crate) fn lookup_thinking_level_map<'a>(map: &'a HashMap<String, Option<String>>, level: ThinkingLevel) -> Option<Option<&'a str>>` (exact lowercase key first, then deterministic case-insensitive fallback via `min_by_key(|(k, _)| k.as_str())`; blank/whitespace mapped value -> `Some(None)`, NOT outer `None`, so it suppresses fallback rather than pretending the key is absent), `pub(crate) fn sanitize_cost_rate(rate: f64) -> f64`, and `pub(crate) fn finite_non_neg_or_zero(v: f64) -> f64`.

- [ ] **Step 1: Add failing tests** for: negative / `1e308` (small `w1h = 1` -> `2e302` finite, large `w1h = 1_000_000` -> `0.0`) / `5e307`-sum / `NaN` / `INFINITY` `ModelCost` in `calculate_cost`, `add_finite_cost` (including non-finite `*dst` and negative `src`), and `anthropic.rs` `cache_write_1h`; `Model::Debug` redacting query secrets/userinfo in `base_url`; `resolve_mapped_thinking_level` case-insensitive keys (exact lowercase winning over `"OFF"`), blank values returning `None`, and `"off" | "none" | "disabled"` -> `"none"` in `openai_reasoning_effort_value`; `catalog::default_base_url("openai-codex" | "openai-chatgpt")` returning `Some("https://api.openai.com/v1")` while `env_api_key_name` stays isolated; `grok-3-mini` `model_thinking_profile` returning `can_disable: false` and `default_level: ThinkingLevel::Low`; `model_discovery.rs` returning `supports_long_cache_retention = None` for custom proxies (updating `line 2429`); `builtin_models_slice()` invariant test (unique `(provider, id)`, `0 < max_tokens < context_window`, finite non-negative costs, parity with `KNOWN_PROVIDERS`).
- [ ] **Step 2: Run** `cargo test -p mehh-ai --lib types::tests catalog::tests model_discovery::tests anthropic::tests openai::tests openai_responses::tests` — verify failures.
- [ ] **Step 3: Implement**
  - `types.rs` + `anthropic.rs:2031-2046`: sanitize rates via `sanitize_cost_rate`, compute `per_tok_1h = if input_rate > 0.0 { (input_rate / 1_000_000.0) * 2.0 } else { cw_rate / 1_000_000.0 }` (divide **before** multiplying `2.0`), wrap every line total and `cost.total` sum in `finite_non_neg_or_zero`, tighten `add_finite_cost` to reject `!src.is_finite() || src < 0.0` and sanitize non-finite `*dst`.
  - `types.rs`: redact `Model::Debug` `base_url` via `http_safety::sanitize_url_for_error`; update `resolve_cache_retention_from` doc comment to include `"false"|"0"|"no"`; implement `lookup_thinking_level_map`.
  - `anthropic.rs`, `openai.rs`, `openai_responses.rs`: reuse `lookup_thinking_level_map` (including `anthropic.rs:443` `is_off_mapped_to_null`); normalize `"off" | "none" | "disabled"` -> `"none"` in `openai_reasoning_effort_value`; mirror non-`Off` `lookup_thinking_level_map == Some(None)` suppression in both `openai.rs:962` and `openai_responses.rs:495`.
  - `catalog.rs` + `model_discovery.rs`: delegate `default_base_url` and `env_api_key_name` to `find_provider_spec`; add `"openai-codex" | "openai-chatgpt" => Some("https://api.openai.com/v1")` to `default_base_url` (note: flips `is_builtin = true` in `models_config.rs:392`, updates `explicit_base_url_providers` at `models_config.rs:737`, and supplies default URL at `1116, 1355`, making `mehh-cli/src/main.rs:200-205` redundant; also check `main.rs:1375` and `interactive/events/tasks.rs:1742`; keep `env_api_key_name` isolated and keep `canonical_catalog_provider` aliasing only `"openai-responses" -> "openai"`); add explicit `grok-3-mini` profile (`can_disable: false`, `levels: [Low, High]`, `default_level: Low`) — keep `openai.rs:380-385` for hand-crafted models omitting `"medium"` (already only reached on map miss); restrict `model_discovery.rs:916-921` (Claude branch only; leave OpenAI `923-934` untouched) using `normalized_url_host == Some("api.anthropic.com")` (non-empty — do NOT reuse `is_official_anthropic_host`, which treats empty `base_url` as official), updating `model_discovery.rs:2429` and leaving `anthropic.rs:722` unchanged for explicit user opt-in; mirror `ModelTier::Compact` (`deepseek-flash`, `deepseek-ai/DeepSeek-V4.1-Flash`) and `ModelTier::Standard` (`gpt-6.2-sol`, `openai/gpt-6.2-sol`, `anthropic/claude-sonnet-5.5`).
- [ ] **Step 4: Run** `cargo test -p mehh-ai --lib types::tests catalog::tests model_discovery::tests anthropic::tests openai::tests openai_responses::tests` — expect PASS.

---

### Task 6 (Wave 2, Step 2 — strictly after Task 2): `transform_messages.rs`, `overflow.rs`, `streaming_json.rs`, `faux.rs` & `stream.rs` cleanup
**Files:**
- Modify: `crates/mehh-ai/src/transform_messages.rs`
- Modify: `crates/mehh-ai/src/overflow.rs`
- Modify: `crates/mehh-ai/src/streaming_json.rs`
- Modify: `crates/mehh-ai/src/faux.rs`
- Modify: `crates/mehh-ai/src/stream.rs` (remove orphaned `blocking_send` after `faux.rs` stops calling it)

- [ ] **Step 1: Add failing tests** for:
  - `transform_messages.rs`: cross-model `ToolCall` -> stripped empty `Assistant` -> `ToolResult` keeping `tool_call_id_map`; intra-turn normalized ID collision for *distinct* raw IDs (`"call:1"` + `"call/1"` + literal `"call_1_2"`) while preserving identical raw IDs (`transform_messages.rs:1469`); `transform_messages_cow` borrowing when `System` follows a matched tool turn; `[Image, Text(placeholder)]` collapsing.
  - `overflow.rs`: `"429 status code: token limit exceeded"`, `"Error 429: too many tokens per second"`, `"HTTP 400: max_tokens exceeds the limit of 8192 tokens"`, `"HTTP 400: Output token limit exceeded"` returning `false`, and `"HTTP 400: context_window_exceeded"` / `"context window exceeded"` returning `true` (keeping `overflow.rs:230, 240` green).
  - `streaming_json.rs`: oversized malformed input AND oversized non-object input capping `Received arguments:` at `retry::MAX_ERROR_BODY_CHARS`.
  - `faux.rs`: handler calling `cancel.cancel()` returning promptly with `Error(Aborted)`; overflow drain cancelled mid-drain (Tokio & sync) emitting best-effort `Error(Aborted)` without double-terminal emission or leaking OS thread.
- [ ] **Step 2: Run** `cargo test -p mehh-ai --lib transform_messages::tests overflow::tests streaming_json::tests faux::tests` — verify failures.
- [ ] **Step 3: Implement**
  - `transform_messages.rs`: accumulate per-turn renames locally (only replacing `tool_call_id_map` after assistant turn is emitted); delete dead `split_error_tool_result_images_cow`; seed `used_ids` with all IDs in the turn (including unchanged IDs), reuse the same mapped ID when a single turn repeats an identical raw ID, and disambiguate *distinct* colliding IDs by replacing the tail with a short suffix within `normalized_id.len()` / provider cap while preserving `|fc_...` boundaries; check unmatched slots in `needs_transform`/`System` deferral; track `previous_emitted_from_image`; remove unreachable pass-2 check (`line 478`).
  - `overflow.rs`: anchor `429` status forms via regex + `"tokens per sec"`/`"requests per sec"`/`"ratelimit"`/`\b(?:tps|itpm|otpm)\b`; narrowly exclude output-only limits (`max_tokens exceeds the limit of`, `output token limit exceeded`) so `overflow.rs:240` stays `true`; add `context[_ ]window[_ ]exceeded`.
  - `streaming_json.rs`: replace `format!` in `repair_json` with stack buffer / `std::fmt::Write::write_fmt`; truncate `Received arguments:` via `truncate_with_ellipsis(..., crate::retry::MAX_ERROR_BODY_CHARS)` (char semantics, avoiding unnecessary pre-truncation `.to_string()`) on both `Ok(_)` and `Err(_)` paths.
  - `faux.rs` + `stream.rs`: check `cancel.is_cancelled()` immediately after `h(...)` returns; emit best-effort `Error(Aborted)` (guarded against double-terminal emission) on mid-stream/overflow cancel; replace sync `blocking_send` with `try_push` + `1-2ms` sleep loop checking `cancel_bg` / `Closed`; remove now-unused `AssistantEventSender::blocking_send` from `stream.rs`.
- [ ] **Step 4: Run** `cargo test -p mehh-ai --lib transform_messages::tests overflow::tests streaming_json::tests faux::tests stream::tests` — expect PASS.

---

### Task 7: Final Full Verification & Independent Sign-Off Review
- [ ] **Step 1:** Run `cargo test -p mehh-ai --lib && cargo test -p mehh-ai --test provider_contracts && cargo clippy --no-deps -p mehh-ai` via `fastsh`.
- [ ] **Step 2:** Run `cargo test -p mehh-coding-agent --lib models_config` via `fastsh` (checks Task 5's `default_base_url` downstream behavior).
- [ ] **Step 3:** Run `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts` as a standalone `run_command` (so Stop hook records it).
- [ ] **Step 4:** Dispatch one fresh read-only `code-reviewer` subagent covering the diff of all files touched in Tasks 1–6; fix any Critical/Important findings and re-run affected tests + standalone guardrails.

## Intentionally Deferred (Non-Blocking Minor / Out of Scope)
- `transform_messages.rs`: `short_hash` unpadded 8-char slice (kept for TS `shortHash` parity & `openai.rs:2314`); redundant `.filter` at line `360`.
- `sse_driver.rs`: `flush_events` `try_send` (called by `pub` `process_events`/`process_chunk`/`finish` methods, currently test-only callers), `"0 seconds"` formatting for sub-second timeout (pinned by test line `750`), unreachable EOF overflow guards (`lines 342-352`).
- `retry.rs`: `collect_header_secrets` stripping only `bearer `/`basic ` (not `token `).
- `types.rs`: unused `StopReason::Deferred`, `assistant_message_to_json`, `tool_call_to_json`, redundant `rename = "durationMs"` (kept for public API stability).
- `crates/mehh-coding-agent/src/compaction.rs:997`: duplicate `truncate_head_with_marker` (outside `mehh-ai` scope).
