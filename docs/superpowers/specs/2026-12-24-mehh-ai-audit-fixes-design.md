# mehh-ai Full Audit Fixes — Short Design

## Intent & Why
Fix all verified Critical (2), Important (28), and co-located low-risk Minor findings from the 5-subagent read-only audit of `crates/mehh-ai/src/` (plus the Wave 3 `refusal_buffer` overwrite regression in `openai.rs` / `openai_responses.rs`) without introducing breaking public-API changes or unrelated refactors.

## Goals, Non-Goals & Anti-Goals
- **Goals:** Eliminate DoS/fail-open gaps in `validation.rs`, URL/matrix secret leaks and drop/cancel hangs in `sse_driver.rs`/`stream.rs`, `refusal_buffer` clobber and `usize::MAX` overflow in `openai.rs`/`openai_responses.rs`, fail-closed `canonicalize` in `unicode.rs`, non-finite/negative cost & `Model::Debug` leaks in `types.rs`/`anthropic.rs`, `tool_call_id_map` drop & dead code in `transform_messages.rs`, false-positive/negative `overflow.rs`, memory amplification in `streaming_json.rs`, cancel/thread-leak bugs in `faux.rs`, and `catalog.rs`/`model_discovery.rs` metadata drift.
- **Non-Goals:** Extracting `SseStreamCore` / `openai_common.rs`, narrowing `lib.rs` `pub use *`, gating `faux`, adding `Cargo.toml` deps (`libc`, `tempfile`), or modifying unrelated dirty files outside `mehh-ai`.
- **Anti-Goals:** Do not alias `openai-codex` / `openai-chatgpt` to `OPENAI_API_KEY` in `env_api_key_name` (keep env lookup isolation matching `auth.rs`). Do not break existing `openai_chat_completions_url` / `provider_contracts.rs` invariants.

## Constraints
- Rust edition 2021, no new `Cargo.toml` dependencies.
- Follow `d:\Mehhcode\AGENTS.md` and `d:\Mehhcode\.agents\rules\mehh-ai.md` (`http_safety.rs` leaf, `Stop -> ToolUse` unless `saw_stop_sequence`, `insert_custom_headers_protected`, `has_overflowed()` before `replace`, `ENV_MUTEX` + `EnvVarGuard`).
- Keep edits surgical and add targeted regression tests for every fixed defect.

## Approaches
1. **Selected — Disjoint in-place fixes in 2 waves + 1 final independent review:** Minimal blast radius, direct regression test per defect, preserves public API (`lib.rs` `pub use *` and `faux`).
2. **Rejected — Combine bug fixes with `SseStreamCore` / `openai_common.rs` refactor & API shrinking:** Mixes breaking changes across 330+ call sites with 30 bug fixes, obscuring regression causes.
3. **Rejected — Critical/security only:** Leaves known Important defects open.

## Approved Behavioral Decisions
- `validation.rs`: `pattern` fails closed on invalid/unsupported/oversized regexes (verified 0 lookahead/lookbehind patterns in `crates/`; update `validate_tool_arguments_handles_oversized_pattern_regex_safely`).
- `transform_messages.rs`: delete dead `split_error_tool_result_images_cow` (0 callers across `crates/`).
- `catalog.rs`: delegate `default_base_url` / `env_api_key_name` to `find_provider_spec`; add `"openai-codex" | "openai-chatgpt" => Some("https://api.openai.com/v1")` to `default_base_url` while keeping `env_api_key_name` isolated.
- Verification: `cargo test -p mehh-ai --lib`, `cargo test -p mehh-ai --test provider_contracts`, `cargo clippy --no-deps -p mehh-ai`, standalone `run_command` for `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts`, and one final read-only `code-reviewer` pass.

## Left to Builder
Exact helper signatures, step-budget constant (`16_384`), truncation cap (`retry::MAX_ERROR_BODY_CHARS` for `arguments_error`), and organizing tests inside each module's existing `#[cfg(test)]` block.
