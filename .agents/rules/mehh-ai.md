---
trigger: model_decision
description: "mehh-ai provider, OAuth, retry, http_safety, and model_discovery DAG & contract invariants."
---

# mehh-ai Invariants

- **Dependency DAG (no cycles):** `http_safety.rs` is the leaf (`DnsPolicyBlockedError`, `percent_encode`/`percent_decode`, `sensitive_token_regex()`, `is_always_blocked_transport_header`, `query_pair_is_sensitive`, `non_empty_trimmed`). Never import `oauth` from `retry` or `model_discovery`.
- **Single shared helpers:**
  - Bounded HTTP body reads: `retry::read_body_bytes_bounded` + `BodyOverflowMode::{Truncate, Error}` and `retry::MAX_ERROR_BODY_BYTES`.
  - Error redaction: `retry::redact_error_body_compact` (512 chars) or `redact_error_body_with_limit(..., retry::MAX_ERROR_BODY_CHARS)` — no literal `4096`/`512` caps. Exact-secret fallback must stay fail-closed (single-pass longest-match, never re-matching inside `[REDACTED]`).
  - SSE providers: route through `sse_driver::spawn_sse_provider_stream`, `parse_sse_index` (no `as usize` casts), and `extract_json_arguments` (enforced by `anti_drift_guardrails.rs`).
  - Env-mutating tests in `mehh-ai`: serialize on `crate::test_env::ENV_MUTEX` + `EnvVarGuard` (never define local per-module mutexes). No `tempfile` dev-dep: use `std::env::temp_dir()` + pid/nanos and clean up.
- **Auth, SSRF & redaction:**
  - `insert_custom_headers` always blocks transport/hop-by-hop headers (`host`, `content-length`, `transfer-encoding`, `connection`, `upgrade`, `te`, `proxy-authorization`, `expect`); `model_discovery.rs` intentionally overrides `anthropic-version`, while SSE streaming must use `insert_custom_headers_protected`.
  - `insert_custom_headers_protected` does **not** lock `authorization`/`x-api-key`: when `api_key.is_some()`, providers must keep active credentials un-overridden and never send both `authorization` and `x-api-key` (verified by `provider_contracts.rs`).
  - Both `refresh_oauth_credential` and `exchange_code_for_tokens_with_state` must validate URLs via `validate_token_url` and build an internal DNS-pinned client via `build_refresh_client(pinned, policy)` (note: `default_http_client()` uses `DnsPolicy::AllowPrivate`).
  - Multi-chunk refusal text must accumulate raw in a bounded `refusal_buffer` (`MAX_ERROR_BODY_BYTES`, UTF-8 boundary safe) and redact once in `finish_into_inner` — never re-concatenate onto an already-redacted/truncated `error_message`.
  - `http_safety::percent_decode_ascii` keeps literal `+` (`plus_as_space = false`) for RFC 3986 paths/matrix params; matrix screening must inspect decoded segments for `%3B`/`%3D`.
- **SSE & model semantics:**
  - Skip blank keepalive `data` when `event != Some("error")`; treat `event: error` as terminal even when JSON lacks an `"error"` key; filter empty error strings (`.filter(|s| !s.is_empty())`); emit `Start` only after `response.created`/`in_progress`/`completed` populates metadata (and never before a first-event error).
  - Cross-check `catalog.rs` / `model_discovery.rs` before accepting external claims about model capabilities (e.g., `deepseek-flash` is DeepSeek V4.1 Flash with `reasoning: true`).
  - `retry::parse_retry_after` preserves ms precision for floats `< 1.0` (`0.3 -> 300ms`) and rounds up floats `>= 1.0` (`1.2 -> 2s`).
  - `ToolCallArgumentsStream::replace` resets `overflowed` by design; guard incremental object/done args with `has_overflowed()`.
  - `agent_loop.rs` requires `StopReason::ToolUse` to execute tools; keep `Stop -> ToolUse` promotion unless `saw_stop_sequence` fired.
  - `faux` in `lib.rs` is used by `bootstrap.rs`, `agent_session/bench.rs`, and 314+ test sites — do not gate it behind `#[cfg(test)]` without workspace-wide feature plumbing.
- **No unapproved deps:** Do not add crates (e.g., `libc` for `O_NOFOLLOW`, `tempfile`) to `Cargo.toml` during review fixes.
- **Guardrail verification:** After the final production Rust edit, run `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts` as a standalone command via `run_command` (chaining with `&&` or running only via `fastsh` MCP can miss the Stop hook).
