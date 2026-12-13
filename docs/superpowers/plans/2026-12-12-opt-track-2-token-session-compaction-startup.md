# Mehhcode Optimization Track 2 (Token Efficiency, Async Session I/O, Compaction & Startup) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Cut per-turn/compaction token usage, remove blocking `sync_all()` disk I/O and full-history clones from async session paths, deduplicate projection/summarization logic, and accelerate startup and `/resume`.

**Architecture:** Track 2 orders changes across `mehh-coding-agent`, `mehh-codemode`, and `mehh-cli` so shared abstractions land before behavior upgrades: compact tool outputs (T1), async & zero-clone session I/O (R3), shared ContextEdit/summarization helpers + `.expect()`/`unreachable!()` removal (Q2 + Q4), worker-model compaction routing + proactive pruning (T3), compact system prompt/skills + pinned date + codemode MCP deferral (T4), cache-safe MOIM injection + persistent `MoimFileCache` (T5), and startup/session-list/MCP/`file_complete` optimizations + `mcp_manager.rs` `.expect()` removal (R7 + Q4).

**Tech Stack:** Rust 2021 workspace (`mehh-codemode`, `mehh-coding-agent`, `mehh-cli`), `tokio` 1.x, `serde`/`serde_json`, Windows PowerShell 5.1.

**Spec:** User Optimization Priority Matrix (T1 [P0], R3 [P0], Q2 [P2], T3 [P1], T4 [P1], T5 [P2], R7 [P2], Q4 [`compaction.rs`, `branch_summarization.rs`, `mcp_manager.rs`]) + `AGENTS.md` + `crates/mehh-cli/tests/{workspace_guardrails,anti_drift_guardrails,wiring_contracts}.rs`.

## Global Constraints

- Rust Edition 2021; Windows PowerShell 5.1 (`;` chaining, never `&&`; write UTF-8 without BOM).
- Zero `.unwrap()`, `panic!()`, `dbg!()`, `todo!()`, `unimplemented!()`, `await_holding_lock`, or `#[allow(clippy::unwrap_used|clippy::panic|warnings)]` in production code.
- Zero raw supplementary emoji characters (`U+1F300..=U+1FAFF`) in `.rs` files (use `\u{...}` escapes in tests).
- `SubagentTool::new(` MUST appear only once in production: inside `AgentSession::build_subagent_tool` (`agent_session/tools.rs`); never use `..Default::default()` on `ToolRuntimeOptions`, `Settings`, `WebSettings`, `SandboxSettings`, or `SubagentTool::clone_for_child`.
- `interactive/commands/mod.rs:354-390` (`split_system_prompt`) literally searches for `"\n\n<tools>\n"`, `"\n\n<rules>\n"`, `"\n\n<project_context>\n"`, `"\n\n<addendum>\n"`, `"\n\n<available_skills>\n"`, `"\n\n<current_date>"`, `"\n\n<cwd>"` — preserve all outer section tags and `\n\n` delimiters.
- Isolate `HOME`/`USERPROFILE`/`HOMEDRIVE`/`HOMEPATH` and provider env vars behind `ENV_MUTEX`/`ENV_LOCK` with test `cwd` inside fake `home/.git`.
- Run targeted checks only (`cargo clippy --no-deps -p <crate> --lib --bins -- -D clippy::unwrap_used -D clippy::panic`, `cargo test -p <crate> --lib|--test <file>`); never run `cargo build --release` or full-workspace test suites locally.
- Run an independent `/requesting-code-review` gate after each task before proceeding to the next.

## Review Focus

- `ToolSearchTool::execute` with `activate: true` via `query` must omit `"parameters"` in tool output yet activate the matching tools in `dynamic_tools`, whereas `activate: false` must include `"parameters"` (pinned in Task 1).
- Proactive old-tool-result pruning (T3) must NEVER prune tool results within the last 4 messages of active history (protecting active turn & recent prefix cache), and must skip full LLM compaction when pruning brings effective tokens below threshold (pinned in Task 4).
- Worker-model compaction routing (T3) must NEVER forward the Lead API key to a different-provider Worker model when the Worker API key is missing, and must fall back to Lead when `worker_model.context_window < estimated_tokens + 8192` (pinned in Task 4).
- `CODEMODE_DEFERRED_MCP_THRESHOLD = 0` (T4) must keep 100% of `mcp__*` server tools callable via `codemode_backing_tools()` while keeping `session.tools()` free of `mcp__*`, and `split_system_prompt` must still round-trip preamble & addendum (pinned in Task 5).
- `list_sessions_in_dir` fast prefix scanner (R7) must still detect `session_info` renames appearing AFTER a >100 KiB `ToolResult` line, honor trailing `PersistedBranchSelection`, and fall back to `FastSessionLine` if JSON keys are reordered (pinned in Task 7).

---

### Task 1 (T1 — P0): Compact `tool_search` & `codemode` JSON Outputs

**Files:**
- Modify: `crates/mehh-coding-agent/src/tool_search.rs:409-487`
- Modify: `crates/mehh-codemode/src/tool.rs:467`

**Evidence:**
- `crates/mehh-coding-agent/src/tool_search.rs:461-486`: the `query` branch always serializes `"parameters": t.parameters()` even when `activate == true` (duplicating schemas already injected into next turn's `tools` array), and all 3 serialization sites (`L433, L452, L481`) use `serde_json::to_string_pretty`.
- `crates/mehh-codemode/src/tool.rs:467`: serializes return values with `serde_json::to_string_pretty(val)`.
- No workspace tests assert pretty-printing (`crates/mehh-codemode/src/lib.rs:297` and `agent_session/tests.rs:1903` check `.contains("Return value:")` / JSON content).

**Consumers:**
- `ToolSearchTool` consumers: `agent_session/tools.rs`, `agent_session/tests.rs`, `mehh-cli/tests/wiring_contracts.rs` (none depend on `parameters` when `activate == true` or on pretty-printed whitespace).
- `CodemodeTool` consumers: `mehh-codemode/src/lib.rs`, `agent_session/tests.rs`.

**Interfaces:**
- Consumes: None.
- Produces: Unchanged `AgentTool::execute` signatures; compact single-line JSON output without `"parameters"` when `tool_search` runs with `activate == true`.

- [ ] **Step 1: Write failing unit tests**

1. In `crates/mehh-coding-agent/src/tool_search.rs`:
   - `tool_search_query_activate_true_omits_parameters_and_is_compact_json`: run `execute` with `{"query": "..."}` (default `activate: true`), assert `!text.contains('\n')`, valid JSON via `serde_json::from_str`, `matches[0]` has `"name"` and `"description"` and `get("parameters").is_none()`, and `dynamic_tools` contains the activated tool.
   - `tool_search_query_activate_false_includes_parameters_compact`: run `execute` with `{"query": "...", "activate": false}`, assert `!text.contains('\n')`, `matches[0].get("parameters").is_some()`, and `newlyActivated` is empty.
2. In `crates/mehh-codemode/src/tool.rs`:
   - `codemode_return_value_uses_compact_json`: return `{a: 1, b: [2, 3]}` from script, assert output contains `"Return value:\n{\"a\":1,\"b\":[2,3]}"` (no multi-line pretty indentation).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib tool_search; cargo test -p mehh-codemode --lib codemode_return_value_uses_compact_json`
Expected: FAIL (`"parameters"` present when `activate: true` and output has newlines).

- [ ] **Step 3: Implement changes in `tool_search.rs` and `mehh-codemode/src/tool.rs`**

1. In `crates/mehh-coding-agent/src/tool_search.rs`:
   - In the `query` branch (`L461-486`): when `activate == true`, build match objects with `{ "name": t.name(), "description": t.description() }` only; include `"parameters": t.parameters()` only when `!activate`.
   - Replace `serde_json::to_string_pretty` with `serde_json::to_string` at `L433`, `L452`, and `L481`.
2. In `crates/mehh-codemode/src/tool.rs:467`: replace `serde_json::to_string_pretty(val)` with `serde_json::to_string(val)`.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-coding-agent --lib tool_search; cargo test -p mehh-codemode --lib; cargo test -p mehh-cli --test wiring_contracts; cargo clippy --no-deps -p mehh-coding-agent -p mehh-codemode --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(tokens): omit duplicate schemas in active tool_search and use compact JSON`, then run `/requesting-code-review`.

---

### Task 2 (R3 — P0): Async Session Persistence & Zero-Clone Context Checks

**Files:**
- Modify: `crates/mehh-coding-agent/src/compaction.rs:176` (expose `pub(crate) fn proactive_compaction_settings_for_tokens`)
- Modify: `crates/mehh-coding-agent/src/session/projection.rs` (add `active_context_has_working_checklist`)
- Modify: `crates/mehh-coding-agent/src/session/storage.rs:799-859` (add `branch_from_async`)
- Modify: `crates/mehh-coding-agent/src/agent_session/compaction.rs:30-51,103-122,154-278,304,353-383,432-503`
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:767-892`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:932,988,1060,1108,1234`

**Evidence:**
- `agent_session/compaction.rs:40,163` and `agent_session/prompt.rs:854` call `self.session.build_context_messages()` (full history clone) purely for token estimation or `<working_checklist>` presence check. `SessionManager::estimate_effective_context_tokens` (`session/projection.rs:222`) already computes exact parity zero-clone (verified by `session/tests.rs:1403`).
- `agent_session/compaction.rs:271-276` (`truncate_oversized_kept_tool_results`) calls sync `append_context_edit` in a loop (N× lock + `sync_all()`), even though all 5 prod callers (`compaction.rs:304`, `signals.rs:932,988,1060,1108`) are inside `async fn`.
- `agent_session/compaction.rs:118` (`apply_prepared_compaction_async`) still calls sync `persist_working_checklist_after_compaction()`; `run_prepared_compaction` (`L372`) calls sync `append_compaction_entry`; `navigate_tree` (`L484-498`) calls sync `branch_from` and sync `append_entry`; `persist_working_checklist_after_compaction_async` (`prompt.rs:883,846`) calls sync `read_bounded_moim` and sync `append_context_edit`.

**Consumers:**
- `interactive/events/signals.rs:932,988,1060,1108` and `agent_session/compaction.rs:304` (switch to `truncate_oversized_kept_tool_results_async().await`).
- `agent_session/tests.rs` sync callers keep calling `truncate_oversized_kept_tool_results` (now batched via single `append_entries`).

**Interfaces:**
- Consumes: `SessionManager::{estimate_effective_context_tokens, prepare_append_entries, execute_prepared_append_async, append_entries}`.
- Produces:
  - `pub(crate) fn proactive_compaction_settings_for_tokens(current_tokens: usize, budget: ContextBudget) -> Option<CompactionSettings>` in `compaction.rs`
  - `pub fn active_context_has_working_checklist(&self) -> bool` on `SessionManager` (`session/projection.rs`)
  - `pub(crate) async fn branch_from_async(&mut self, entry_id: &str) -> Result<()>` on `SessionManager` (`session/storage.rs`)
  - `pub async fn truncate_oversized_kept_tool_results_async(&mut self) -> Result<bool>` on `AgentSession` (`agent_session/compaction.rs`)

- [ ] **Step 1: Write failing unit tests**

1. In `crates/mehh-coding-agent/src/session/tests.rs`: `active_context_has_working_checklist_matches_build_context_across_compaction_and_edits` — build a real session with `Message`, `Compaction`, `CustomMessage`, and `ContextEdit`, covering (a) a `<working_checklist>` inside `first_kept_pos..comp_pos` right after `Compaction`, (b) a `CustomMessage` carrying a checklist, and (c) an orphaned `ToolResult` carrying a checklist whose parent `Assistant` was deleted by `ContextEdit` (must return `false`); assert `session.active_context_has_working_checklist() == last_working_checklist_in_messages(&session.build_context_messages()).is_some()` at every step.
2. In `crates/mehh-coding-agent/src/agent_session/tests.rs`: `truncate_oversized_kept_tool_results_batches_context_edits_in_single_append` — create 3 oversized kept tool results, run `truncate_oversized_kept_tool_results_async().await`, assert all 3 `ContextEdit` entries are persisted on disk and subsequent `estimate_effective_context_tokens` drops below window.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib active_context_has_working_checklist`
Expected: FAIL (`no method named active_context_has_working_checklist`).

- [ ] **Step 3: Implement zero-clone helpers and async persistence paths**

1. `compaction.rs:176`: change `fn proactive_compaction_settings_for_tokens` visibility to `pub(crate)`.
2. `session/projection.rs`: add `pub fn active_context_has_working_checklist(&self) -> bool`: resolve `(comp_pos, first_kept_pos)` identically to `build_context_messages()`, collect `present_call_ids` from surviving **effective** `Assistant` entries across both `[first_kept_pos..comp_pos]` and `[comp_pos + 1..]` (honoring `ContextEdit`: both `None` deletions AND `Some(...)` text replacements that replace an `Assistant` message with plain text drop its prior `ToolCall` IDs so matching `ToolResult`s become orphaned), and check `Message::User`, `CustomMessage`, and non-orphaned `Message::ToolResult` across BOTH windows using `trailing_closed_moim_span` + `is_generated_checklist_block` (exact parity with `last_working_checklist_in_messages`, zero `Message` cloning).
3. `session/storage.rs`: add `pub(crate) async fn branch_from_async(&mut self, entry_id: &str) -> Result<()>` mirroring `storage.rs:804-854` (only clone `self.header` + `self.entries` into `spawn_blocking` when `!self.header_persisted`; when `self.header_persisted == true`, set `needs_leading_newline = true` before `spawn_blocking` and send only the single serialized `PersistedBranchSelection` line so the hot path stays zero-clone; commit `header_persisted`/`needs_leading_newline`/`leaf_id` only after `Ok(())`).
4. `agent_session/compaction.rs`:
   - `prepare_proactive_compaction`: replace `build_context_messages()` + `proactive_compaction_settings_for_entries` with `proactive_compaction_settings_for_tokens(self.session.estimate_effective_context_tokens(overhead_tokens), budget)`.
   - Extract `collect_oversized_kept_tool_result_edits(&self) -> Vec<(String, crate::session::ContextEditableContent)>` using `self.session.estimate_effective_context_tokens(overhead_tokens)`. Implement sync `truncate_oversized_kept_tool_results` with a single batched `self.session.append_entries(...)` and async `truncate_oversized_kept_tool_results_async` with `prepare_append_entries` + `execute_prepared_append_async`.
   - `apply_prepared_compaction_async` (`L118`): call `self.persist_working_checklist_after_compaction_async().await`.
   - `run_prepared_compaction` (`L372`): replace `self.append_compaction_entry(...)` with `prepare_append_entries` + `execute_prepared_append_async`.
   - `navigate_tree` (`L484-498`): use `self.session.branch_from_async(target_id).await?` and `prepare_append_entries` + `execute_prepared_append_async` for `BranchSummary`. Also add `apply_tree_navigation_async` for `interactive/events/signals.rs:1234`.
5. `agent_session/prompt.rs`:
   - `needs_post_compaction_working_checklist`: return `!self.session.active_context_has_working_checklist()`.
   - Split `plan_post_compaction_working_checklist_edit(&self, block: &str) -> Option<(String, ContextEditReplacement)>` out of `persist_working_checklist_after_compaction_with_block`.
   - In `persist_working_checklist_after_compaction_async`: check `self.trusted` BEFORE calling `tokio::task::spawn_blocking(move || read_bounded_moim(&cwd)).await`, and persist the edit via `prepare_append_entries` + `execute_prepared_append_async`.
6. `interactive/events/signals.rs:932,988,1060,1108` -> `truncate_oversized_kept_tool_results_async().await`, and `L1234` -> `apply_tree_navigation_async(...).await`.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-coding-agent --lib session::tests; cargo test -p mehh-coding-agent --lib agent_session::tests::case_b_overflow; cargo test -p mehh-coding-agent --lib agent_session::tests::wave4a_overflow; cargo test -p mehh-coding-agent --lib agent_session::tests::navigate_tree; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(session): remove blocking sync_all on async paths and zero-clone context checks`, then run `/requesting-code-review`.

---

### Task 3 (Q2 + Q4-`compaction`/`branch` — P2/P3): Unify ContextEdit Projection, Summarization Request Builder & Remove `.expect()`/`unreachable!()`

**Files:**
- Modify: `crates/mehh-coding-agent/src/session/projection.rs:44-143,266-385,723-760`
- Modify: `crates/mehh-coding-agent/src/compaction.rs:416-469,705-748,807-836,1019-1157`
- Modify: `crates/mehh-coding-agent/src/branch_summarization.rs:135-321,334-450`
- Modify: `crates/mehh-coding-agent/src/agent_session/compaction.rs:175-203`
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:769-801`

**Evidence:**
- `ContextEdit` map construction, 3-kind entry projection (`Message`/`CustomMessage`/`BranchSummary`), and `last_compaction_pos` -> `first_kept_pos` window resolution are duplicated in 6 places (`session/projection.rs` x2, `compaction.rs`, `branch_summarization.rs`, `agent_session/compaction.rs`, `agent_session/prompt.rs`).
- `compact_with_provider` (`compaction.rs:1019-1157`) and `generate_branch_summary` (`branch_summarization.rs:334-450`) duplicate budget computation, `MAX_CUSTOM_INSTRUCTIONS_CHARS = 4_000`, tail-preserving truncation, `Context`/`StreamOptions` setup, stream collection, and `<read-files>`/`<modified-files>` appendix.
- Production panic paths: `compaction.rs:826` (`turn_start.expect("turn_start checked above")`) and `branch_summarization.rs:256` (`_ => unreachable!()`).

**Consumers:**
- Internal `pub(crate)` helpers consumed by `compaction.rs`, `branch_summarization.rs`, `agent_session/compaction.rs`, `agent_session/prompt.rs`, and Task 4 (T3).

**Interfaces:**
- Consumes: Task 2 session projection state.
- Produces:
  - In `crates/mehh-coding-agent/src/session/projection.rs`:
    - `pub(crate) fn collect_context_edits<'a, E: std::borrow::Borrow<SessionEntry>>(entries: &'a [E]) -> HashMap<&'a str, &'a Option<ContextEditReplacement>>`
    - `pub(crate) fn find_compaction_window<'a, E: std::borrow::Borrow<SessionEntry>>(entries: &'a [E]) -> Option<(usize, &'a str, usize)>` (returns `(compaction_pos, summary, first_kept_pos)`)
    - `pub(crate) fn project_entry_with_edits(entry: &SessionEntry, edits: &HashMap<&str, &Option<ContextEditReplacement>>, removed_result_ids: &mut HashSet<String>) -> Option<Message>`
    - `pub(crate) fn clean_orphaned_tool_pairs(messages: &mut Vec<Message>, edited_removed_result_ids: &HashSet<String>)`
  - In `crates/mehh-coding-agent/src/compaction.rs`:
    - `pub(crate) struct SummarizationRequest<'a> { pub serialized_conv: String, pub previous_summary: Option<&'a str>, pub prompt_template: &'a str, pub wrap_conversation_tag: bool, pub custom_instructions: Option<&'a str>, pub custom_instructions_prefix: &'a str, pub read_files: &'a [String], pub modified_files: &'a [String], pub summary_preamble: Option<&'a str>, pub empty_summary_error: &'static str, pub error_prefix: &'static str, pub max_tokens: Option<u64> }`
    - `pub(crate) async fn run_summarization_request(req: SummarizationRequest<'_>, model: &Model, provider: &dyn LlmProvider, api_key: Option<&str>, cancel: CancellationToken) -> Result<String>`

- [ ] **Step 1: Write characterization test for shared projection parity**

In `crates/mehh-coding-agent/src/session/tests.rs`, add `shared_projection_helpers_match_compaction_and_branch_edits`: build entries with `Compaction`, `ContextEdit` (delete + replace), and orphaned tool pair, and assert `collect_context_edits`, `find_compaction_window`, `project_entry_with_edits`, and `clean_orphaned_tool_pairs` match expected messages cleanly.

- [ ] **Step 2: Extract shared projection helpers in `session/projection.rs` and wire all 6 sites**

1. Implement and expose `collect_context_edits`, `find_compaction_window`, `project_entry_with_edits`, and `clean_orphaned_tool_pairs` as `pub(crate)` in `session/projection.rs` (generic over `E: Borrow<SessionEntry>` so callers avoid `Vec<&SessionEntry>` copies).
2. Replace duplicated `ContextEdit` / window lookups across `session/projection.rs`, `compaction.rs`, `branch_summarization.rs`, `agent_session/compaction.rs`, and `agent_session/prompt.rs`. Keep `project_token_summary`'s zero-clone `push_entry_slot` (sharing only `collect_context_edits` and window resolution so Task 2's zero-clone guarantee stays intact), and preserve `branch_summarization.rs`'s explicit `removed_call_ids` semantics on budget-trimmed branches.
3. Replace `compaction.rs:826` (`turn_start.expect(...)`) with safe `if let Some(ts) = turn_start.filter(...) { ts } else { ... }`.
4. Replace `branch_summarization.rs:256` (`_ => unreachable!()`) using `find_compaction_window` (zero `unreachable!()`).

- [ ] **Step 3: Extract `run_summarization_request` in `compaction.rs` and delegate from `compact_with_provider` and `generate_branch_summary`**

Share `total_budget_chars`, `MAX_CUSTOM_INSTRUCTIONS_CHARS = 4_000`, tail-preserving conversation truncation, `Context`/`StreamOptions`, stream collection, and `<read-files>`/`<modified-files>` appendix inside `run_summarization_request`. Preserve exact prompt labels (`compaction.rs` uses `"\n\nCustom Instructions:\n"` with `summary_preamble: None`; `branch_summarization.rs` uses `"\n\nAdditional focus: "` with `wrap_conversation_tag: true` and `summary_preamble: Some(BRANCH_SUMMARY_PREAMBLE)`).

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-coding-agent --lib compaction; cargo test -p mehh-coding-agent --lib branch_summarization; cargo test -p mehh-coding-agent --lib session::tests; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings, zero `.expect(`/`unreachable!(` in production lines of `compaction.rs` and `branch_summarization.rs`.

- [ ] **Step 5: Commit & review gate**

Commit with `refactor(compaction): unify ContextEdit projection, summarization request builder, and remove panic paths`, then run `/requesting-code-review`.

---

### Task 4 (T3 — P1): Worker-Model Compaction Routing, `max_tokens` Cap, Enriched Tool Metadata & Proactive Pruning

**Files:**
- Modify: `crates/mehh-coding-agent/src/compaction.rs:26-29,474-628,852-875,1019-1157`
- Modify: `crates/mehh-coding-agent/src/branch_summarization.rs:334-450`
- Modify: `crates/mehh-coding-agent/src/agent_session/compaction.rs:30-51,125-150,353-383,432-503`
- Modify: `crates/mehh-coding-agent/src/interactive/events/tasks.rs:140-611`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:814-826`
- Modify: `crates/mehh-coding-agent/src/interactive/events/mod.rs:519`

**Evidence:**
- All 6 compaction / branch summarization call sites (`agent_session/compaction.rs:362,471` and `interactive/events/tasks.rs:298,404,487,572`) hardcode Lead `self.model`/`self.provider`/`self.api_key` even when `lead_worker` has a cheaper `worker_model` configured.
- `run_summarization_request` leaves `StreamOptions.max_tokens = None`.
- `serialize_conversation` (`compaction.rs:580-622`) emits `[Tool result]: ` without `tr.tool_name` or `tr.is_error`, and `TOOL_CALL_ARG_MAX_CHARS = 1000` caps per-arg without a per-`ToolCall` total cap.
- `CompactionPreparation.turn_prefix_messages` (`L477`) has 0 external callers (all 11 workspace refs are inside `compaction.rs`), is always `Vec::new()`, and is never persisted in JSONL.
- `truncate_oversized_kept_tool_results` only runs after an API overflow failure (`>= context_window - 256`).

**Consumers:**
- `CompactionPreparation` JSON deserializers: removing `turn_prefix_messages` remains backward-compatible with older serialized payloads because serde ignores unknown fields by default (add test asserting old JSON containing `"turn_prefix_messages": []` still deserializes).
- All 6 compaction/branch callers consume `AgentSession::summarization_target(&self, estimated_input_tokens: usize)`.

**Interfaces:**
- Consumes: `run_summarization_request` (Task 3), `estimate_effective_context_tokens` & `prepare_append_entries` / `execute_prepared_append_async` (Task 2).
- Produces:
  - `pub(crate) fn summarization_target(&self, estimated_input_tokens: usize) -> (Model, Arc<dyn LlmProvider>, Option<String>)` on `AgentSession`
  - `pub(crate) async fn prune_oversized_old_tool_results_async(&mut self) -> Result<bool>` on `AgentSession`
  - `const TOOL_CALL_TOTAL_ARGS_MAX_CHARS: usize = 2000;` and `const PROACTIVE_PRUNE_TOOL_RESULT_MIN_BYTES: usize = 12 * 1024;` and `const PROACTIVE_PRUNE_TAIL_PROTECT_MESSAGES: usize = 4;`

- [ ] **Step 1: Write failing unit tests**

1. In `crates/mehh-coding-agent/src/compaction.rs`:
   - `serialize_conversation_includes_tool_name_error_marker_and_caps_total_args`: verify `[Tool result (bash, ERROR)]: `, `[Tool result (read)]: `, empty `tool_name` (`[Tool result (ERROR)]: ` / `[Tool result]: `), and a `ToolCall` with 5 args of 800 chars each capped at `<= TOOL_CALL_TOTAL_ARGS_MAX_CHARS` (2000 chars total + truncation notice). Also update existing `compaction.rs:1968` assertion to `"[User]: hello\n\n[Tool result (read)]: actual output"`.
   - `compaction_preparation_deserializes_legacy_json_with_turn_prefix_messages`: deserialize JSON containing `"turn_prefix_messages": []` into `CompactionPreparation` and assert `Ok(...)`.
   - `compact_with_provider_sets_bounded_max_tokens`: assert `FauxProvider` recorded `StreamOptions.max_tokens == Some(4096.min(model.max_tokens.max(1024)))`.
2. In `crates/mehh-coding-agent/src/agent_session/tests.rs` & interactive tests:
   - `summarization_target_prefers_worker_when_context_fits_and_falls_back_when_small_or_unkeyed`: test 4 cases (worker fits + keyed -> worker; keyless local/faux worker -> worker; worker context_window < estimated + 8192 -> lead; different-provider worker with `worker_api_key == None` -> lead, never leaking lead key).
   - `proactive_pruning_truncates_old_large_tool_results_but_protects_last_4_messages`: create an old > 12 KiB `ToolResult` (>= 4 projected messages from tail, even with metadata entries at tail), an already-pruned/deleted `ContextEdit` entry, and a recent > 12 KiB `ToolResult` (within last 4 projected messages); trigger proactive path and assert only the eligible old result gets a `ContextEdit`, re-running is idempotent, and if tokens drop below threshold, full LLM compaction is skipped.
   - `apply_refreshed_session_key_routes_cross_provider_worker_key` and interactive Worker-to-Lead fallback test when Worker refresh returns `None`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib serialize_conversation_includes_tool_name`
Expected: FAIL.

- [ ] **Step 3: Implement T3 changes**

1. `compaction.rs`:
   - Remove dead `pub turn_prefix_messages: Vec<Message>` from `CompactionPreparation` (update internal `compaction.rs` tests) and update `compaction.rs:1968`.
   - In `serialize_conversation`: emit `[Tool result ({tool_name}{err_tag})]: ` when `tr.tool_name` is non-empty (`err_tag` = `", ERROR"` if `tr.is_error` else `""`), or `[Tool result (ERROR)]: ` / `[Tool result]: ` when `tr.tool_name` is empty; track remaining budget `TOOL_CALL_TOTAL_ARGS_MAX_CHARS = 2000` across all arguments of each `ToolCall`.
   - In `run_summarization_request`: set `max_tokens: req.max_tokens.or_else(|| Some(4096.min(model.max_tokens.max(1024))))`.
2. `agent_session/compaction.rs`, `interactive/events/{tasks.rs,signals.rs,mod.rs}`:
   - Add `fn provider_allows_missing_api_key(model: &Model) -> bool` (returns `true` for `provider`/`api` == `"faux"` or loopback `base_url` via `mehh_ai::http_safety::is_loopback_host`, which is already `pub` at `crates/mehh-ai/src/http_safety.rs:90` and re-exported in `crates/mehh-ai/src/lib.rs:16,39` — reuse it directly instead of duplicating `mcp_manager.rs:151`'s private helper) and `pub(crate) fn summarization_target(&self, estimated_input_tokens: usize) -> (Model, Arc<dyn LlmProvider>, Option<String>)`: lock `self.lead_worker`, read `lw.worker_api_key.clone()` directly (public field on `LeadWorkerManager`, never copying lead key across providers), and use worker iff `(worker_key.is_some() || provider_allows_missing_api_key(&worker_model))` and `worker_model.context_window as usize >= estimated_input_tokens.saturating_add(8192)`; else return `(self.model.clone(), Arc::clone(&self.provider), self.api_key.clone())`.
   - Wire `summarization_target` into `run_prepared_compaction` and `navigate_tree`. Across the 4 interactive task starters (`tasks.rs:140-611`), snapshot BOTH Lead and candidate Worker metadata (`model`, `provider`, `existing_key`, `is_same_provider`) into the spawned tasks: in `start_turn_preparation`, resolve the final summarization target *after* async `new_api_key` and `new_worker_api_key` complete; in `start_overflow_compaction`, `start_manual_compaction`, and `start_tree_navigation`, pass `has_explicit_key && is_same_provider` for Worker refresh and fall back to Lead (refreshing Lead key if needed) when Worker refresh fails or returns `None` for a key-requiring provider; update `apply_refreshed_session_key` (`signals.rs:814-826`) to also route cross-provider Worker keys to `session.set_worker_api_key_for_provider(&provider_name, key)`.
   - Add `prune_oversized_old_tool_results_async(&mut self) -> Result<bool>`: only runs when proactive compaction threshold is met; restricts scan to the active post-compaction window `first_kept_pos..`, honors existing `ContextEdit` entries (skipping deleted entries and measuring replaced text so pruning is strictly idempotent and only emits edits that reduce below 12 KiB), and counts `PROACTIVE_PRUNE_TAIL_PROTECT_MESSAGES = 4` across *projected active messages* (ignoring `ContextEdit`/`Label`/`ModelChange` metadata entries); replaces oversized old results via a single batched `ContextEdit` (`prepare_append_entries` + `execute_prepared_append_async`); invoke it in BOTH `run_proactive_compaction()` AND the interactive async submit path before `start_turn_preparation` (`interactive/events/mod.rs:519`), re-checking `prepare_proactive_compaction()` afterward!

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-coding-agent --lib compaction; cargo test -p mehh-coding-agent --lib branch_summarization; cargo test -p mehh-coding-agent --lib agent_session::tests::summarization_target; cargo test -p mehh-coding-agent --lib agent_session::tests::proactive_pruning; cargo test -p mehh-coding-agent --lib agent_session::tests::cache_opt_worker_context_window; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(compaction): route summaries to worker model, cap max_tokens, enrich tool metadata, and prune old results`, then run `/requesting-code-review`.

---

### Task 5 (T4 — P1): Compact System Prompt & Skills XML, Pin `session_date`, Lower Codemode MCP Threshold

**Files:**
- Modify: `crates/mehh-coding-agent/src/system_prompt.rs:10-49,194-375,408-569`
- Modify: `crates/mehh-coding-agent/src/skills.rs:258-283,363-387`
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:163,200-260,513-650,1247-1273,1571-1592`
- Modify: `crates/mehh-coding-agent/src/agent_session/tools.rs:54-117`
- Modify: `crates/mehh-coding-agent/src/agent_session/tests.rs:1909-2103`

**Evidence:**
- `system_prompt.rs:10-39,214-225`: `tool_summary` repeats full descriptions for all 17 tools already provided in the API `tools` JSON schema, plus verbose 3-branch web rules.
- `skills.rs:258-283`: emits multi-line 2–4 space indented XML per skill.
- `interactive/commands/mod.rs:354-390` (`split_system_prompt`): depends on literal `"\n\n<tools>\n"`, `"\n\n<rules>\n"`, `"\n\n<project_context>\n"`, `"\n\n<addendum>\n"`, `"\n\n<available_skills>\n"`, `"\n\n<current_date>"`, `"\n\n<cwd>"`.
- `agent_session/mod.rs:1582`: calls `current_utc_date()` live on every `rebuild_system_prompt()` (cache miss at UTC midnight).
- `agent_session/tools.rs:63`: uses `DEFERRED_MCP_TOOL_THRESHOLD = 20` even when `enable_codemode == true`, pushing up to 20 MCP tool schemas into `self.tools` every turn.

**Consumers:**
- `interactive/commands/mod.rs:354-390` (`split_system_prompt`) + `interactive/tests.rs:1693,1799`.
- `system_prompt.rs` unit tests (`L408-430`, `L459-484`, `L487-511`), `lib.rs:434-443`, `tests/test_tui_headless_e2e.rs:457-481`.
- `skills.rs:363-387` (`test_format_skills_for_prompt`).
- `agent_session/tests.rs:1909-2103` (`sync_mcp_tools_transitions_between_deferred_codemode_and_small_or_tool_search_sets` & `codemode_deferral_threshold_boundary_and_repeated_enable_idempotency`).
- `mehh-cli/tests/wiring_contracts.rs`.

**Interfaces:**
- Consumes: None.
- Produces:
  - `pub const CODEMODE_DEFERRED_MCP_THRESHOLD: usize = 0;` in `agent_session/mod.rs` (re-exported via `lib.rs`)
  - `pub(crate) fn build_system_prompt_with_skills_and_preloaded_context_and_date(..., date: &str) -> String` in `system_prompt.rs`
  - `session_date: String` field on `AgentSession` (initialized at session creation, updated in `on_session_switched`)

- [ ] **Step 1: Write failing unit tests**

1. In `crates/mehh-coding-agent/src/system_prompt.rs`:
   - `compact_tools_list_omits_redundant_descriptions_and_preserves_split_tags`: assert `<tools>\n- read\n- write\n...` (no `: Read file contents...`), and `split_system_prompt` still recovers preamble & addendum.
   - `pinned_date_override_keeps_system_prompt_stable`: call `build_system_prompt_with_skills_and_preloaded_context_and_date(..., "2026-01-01")` and assert `<current_date>\n2026-01-01\n</current_date>`.
2. In `crates/mehh-coding-agent/src/skills.rs`:
   - Update `test_format_skills_for_prompt` to assert compact `<skill name="test-skill" location="...">...&amp; special chars &lt;foo&gt;...</skill>` inside `<available_skills>\n...\n</available_skills>` with no leading indentation spaces.
3. In `crates/mehh-coding-agent/src/agent_session/tests.rs`:
   - `codemode_defers_all_mcp_server_tools_while_keeping_codemode_backing_access`: enable codemode with 3 `mcp__*` tools + `list_mcp_resources`; assert 0 `mcp__*` in `session.tools()`, 3 in `codemode_deferred_tool_count()`, and all 3 present in `codemode_backing_tools()`.
   - `session_date_stays_pinned_across_rebuild_and_refreshes_on_session_switch`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib compact_tools_list; cargo test -p mehh-coding-agent --lib test_format_skills_for_prompt`
Expected: FAIL.

- [ ] **Step 3: Implement T4 changes**

1. `system_prompt.rs`:
   - Delete dead `fn tool_summary` (`L10-39`, prevents `clippy -- -D warnings` `dead_code` error) and format `<tools>` entries as `- {name}` (compact list; API `tools` JSON already supplies descriptions). Keep concise `<rules>` lines for shell preference, web awareness (`live internet` / `Do not claim you lack internet access` when `web_search`/`web_fetch` enabled), and `apply_patch` preference (`Prefer apply_patch for multi-file edits, renames, or deletions`).
   - Make `pub(crate) fn current_utc_date() -> String` (`L41`), accept `date: &str` in `build_system_prompt_with_context_slice`, and add `pub(crate) fn build_system_prompt_with_skills_and_preloaded_context_and_date`; keep existing public `build_system_prompt*` functions calling `current_utc_date()` for compatibility.
   - Update `test_web_tools_add_explicit_awareness_and_omit_when_disabled` and `test_apply_patch_prompt_summary_and_rule_gated_on_tool` to assert `- web_search`, `- apply_patch`, `- undo_edit` and the concise rules.
2. `skills.rs:258-283`: emit `<available_skills>\n<skill name="{escaped_name}" location="{escaped_loc}">{escaped_desc}</skill>\n</available_skills>` (single line per skill, no leading whitespace).
3. `agent_session/mod.rs`:
   - Add `pub const CODEMODE_DEFERRED_MCP_THRESHOLD: usize = 0;`.
   - Add `session_date: String` initialized to `crate::system_prompt::current_utc_date()` in `new_with_options`, refreshed in `on_session_switched` before `refresh_web_tools()`, and passed into `build_system_prompt_with_skills_and_preloaded_context_and_date` in `rebuild_system_prompt`.
4. `agent_session/tools.rs:63`: use `let defer_threshold = if enable_codemode { CODEMODE_DEFERRED_MCP_THRESHOLD } else { DEFERRED_MCP_TOOL_THRESHOLD };`. Update BOTH `sync_mcp_tools_transitions_between_deferred_codemode_and_small_or_tool_search_sets` (`agent_session/tests.rs:1968-1999`, asserting `codemode` defers `tools_2` into `cm_22.tools()` with 0 eager `mcp__*` and testing `codemode=false` for eager exposure) AND `codemode_deferral_threshold_boundary_and_repeated_enable_idempotency` (`L2010-2103`) to verify `enable_codemode == false` (20 vs 21) and `enable_codemode == true` (defers immediately above 0 while preserving idempotency & backing tools). **Intentional tradeoff note:** because `SubagentTool` filters out `"codemode"`, setting `CODEMODE_DEFERRED_MCP_THRESHOLD = 0` moves all `mcp__*` server tools into `codemode_deferred_tools` (leaving only the 3 MCP resource meta-tools in `visible_mcp`), so subagents no longer inherit 1..=20 `mcp__*` tools when `--codemode` is enabled (matching existing `> 20` behavior and saving tokens for both parent and subagent).

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-coding-agent --lib system_prompt; cargo test -p mehh-coding-agent --lib skills; cargo test -p mehh-coding-agent --lib codemode_deferral; cargo test -p mehh-coding-agent --lib test_split_system_prompt; cargo test -p mehh-coding-agent --test test_tui_headless_e2e cache_opt_available_skills; cargo test -p mehh-cli --test wiring_contracts; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(tokens): compact system prompt/skills XML, pin session_date, and defer MCP tools under codemode`, then run `/requesting-code-review`.

---

### Task 6 (T5 — P2): Cache-Safe MOIM Tail Append, ToolResult Deduplication & Persistent `MoimFileCache`

**Files:**
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs` (store `moim_file_cache: Arc<std::sync::Mutex<crate::todo::MoimFileCache>>` on `AgentSession`)
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:305-322,448-621`
- Modify: `crates/mehh-coding-agent/src/agent_session/tests.rs:1395-1438`

**Evidence:**
- `agent_session/prompt.rs:584-604` (`_ =>` branch in `prepare_request`): inserts synthetic `Message::User(block)` at `insert_idx` (immediately after leading `Message::System`, BEFORE existing `Assistant`/`ToolResult` messages), invalidating the entire prompt cache on continuation turns.
- `agent_session/tests.rs:1395-1438` (`prepare_request_inserts_fallback_moim_user_after_leading_system_messages`) explicitly tested `[System, Assistant]` -> `[System, User, Assistant]` (the old cache-busting behavior) and must be updated to assert `[System, Assistant, User]`.
- `agent_session/prompt.rs:499-515`: repeated MOIM disk changes across tool turns append new `<working_checklist>` blocks onto the tail `ToolResult` without replacing an earlier generated MOIM block on that same `ToolResult`.
- `agent_session/prompt.rs:306,448`: reads `MOIM.md` uncached at `L306` and creates a brand-new `MoimFileCache::new()` at `L448` on every prompt turn (double disk read on turn 1).

**Consumers:**
- `AgentSession` internal `prepare_prompt_content` / `prepare_request` hook; `agent_session/tests.rs` MOIM tests (12 tests).

**Interfaces:**
- Consumes: `crate::todo::MoimFileCache` (`todo.rs:219-283`).
- Produces: Persistent `moim_file_cache: Arc<std::sync::Mutex<crate::todo::MoimFileCache>>` on `AgentSession`.

- [ ] **Step 1: Write/update failing tests in `crates/mehh-coding-agent/src/agent_session/tests.rs`**

1. Update `prepare_request_inserts_fallback_moim_user_after_leading_system_messages` (`L1395-1438`) -> `prepare_request_appends_fallback_moim_user_at_tail_to_preserve_prefix_cache`:
   - For `[System("compaction summary"), Assistant("earlier assistant")]`, assert `out_msgs` is `[System, Assistant, User]` (appended at tail, preserving prefix `[System, Assistant]`).
   - Also test `[System("compaction summary")]` -> `[System, User]`.
2. Add `prepare_request_replaces_existing_moim_delta_on_same_tool_result`:
   - Seed active `todo_state` items + a `TodoTool` `ToolResult` carrying a `<working_checklist>`, then mutate `.mehh/MOIM.md` on disk and invoke `prepare_request`; assert BOTH active TODO items AND updated `MOIM.md` survive inside a single `<working_checklist>` block (no erased TODOs and no stacked duplicate blocks).
3. Add `prepare_prompt_reuses_session_moim_file_cache_across_turns`:
   - Seed an aged (>2s) `.mehh/MOIM.md`, call `prepare_prompt("hi")` + run `prepare_request` hook, assert `moim_file_cache` `read_count == 1` (no duplicate disk read on turn 1).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib prepare_request_appends_fallback_moim`
Expected: FAIL.

- [ ] **Step 3: Implement T5 changes in `agent_session/mod.rs` and `agent_session/prompt.rs`**

1. Add `pub(super) moim_file_cache: Arc<std::sync::Mutex<crate::todo::MoimFileCache>>` to `AgentSession` (initialized once in `new_with_options`).
2. In `prepare_prompt_content` (`L305-322`): read MOIM via `mehh_ai::lock_recover(&self.moim_file_cache).read_cached(&self.cwd)` instead of uncached `read_bounded_moim`, and clone `Arc::clone(&self.moim_file_cache)` into `prepare_request` instead of `MoimFileCache::new()`.
3. In `prepare_request` `_ =>` branch (`L584-604`): push synthetic `Message::User` at the tail (`msgs.push(...)`) instead of inserting at `insert_idx` before existing non-system messages.
4. In `Some(Message::ToolResult(_))` (`L481-516`): inspect `trailing_generated_moim_spans` (preserving any literal user-pasted tags); if a trailing generated `<working_checklist>` block is already present on that `ToolResult`, replace it in-place with `block_opt.as_deref().unwrap_or(file_block)` (keeping both active TODOs and updated `MOIM.md` so TODOs are never erased); otherwise append `file_block`.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-coding-agent --lib moim; cargo test -p mehh-coding-agent --lib working_checklist; cargo test -p mehh-coding-agent --test test_todo_moim; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(tokens): append fallback MOIM at tail, deduplicate tool-result checklists, and persist MoimFileCache`, then run `/requesting-code-review`.

---

### Task 7 (R7 + Q4-`mcp_manager.rs` — P2/P3): Startup, `list_sessions_in_dir`, MCP Roots/Reload, `file_complete` & Single `SubagentTool` Build

**Files:**
- Modify: `crates/mehh-coding-agent/src/session/storage.rs:142-310`
- Modify: `crates/mehh-coding-agent/src/mcp_manager.rs:281-360,445-630,798-861,1176-1213,1299,1453`
- Modify: `crates/mehh-coding-agent/src/file_complete.rs:13-18,113-156,256`
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:480-650,1565-1568`
- Modify: `crates/mehh-coding-agent/src/agent_session/tools.rs:378-387`
- Modify: `crates/mehh-cli/src/bootstrap.rs:401-536`

**Evidence:**
- `session/storage.rs:177-275`: `list_sessions_in_dir` uses default 8 KiB `BufReader` and runs `serde_json::from_str::<FastSessionLine>(trimmed)` across every full line even after `first_prompt.is_some()` (lexing multi-MB `ToolResult` payloads). `SessionEntry` (`types.rs:475-483`) always serializes `id`, `parentId`, `timestamp`, `"type"` at the start of the JSON object.
- `mcp_manager.rs:823`: `connect_server_internal` calls `cwd_to_root_uri(cwd)` (`std::fs::canonicalize()`) per server inside `join_all`; `reload_configs_from_disk` (`L1176`), `connect_from_configs_with_trust` (`L445`), and `connect_from_configs_with_sandbox_state` (`L457`) run `load_mcp_configs_with_trust` synchronously on the async executor; `L322-323` has production `.expect("srv.allowed_domains=Some produces Some")`.
- `file_complete.rs:13-18`: `CachedWalkEntry` allocates a 3rd `String` (`file_name_lower`) that is strictly a suffix of `rel_lower` after the last `'/'` (only 1 reader at `L256`).
- `agent_session/tools.rs:378-387`: `refresh_subagent_tool_only()` unconditionally builds `SubagentTool` before checking whether `"subagent"` is in `self.tools`; `bootstrap.rs:432-527` builds `SubagentTool` 2–3 times during startup.

**Consumers:**
- `list_sessions_in_dir`: `session/storage.rs:138`, `mehh-cli/src/main.rs:561`.
- `CachedWalkEntry`: strictly private to `file_complete.rs`.
- `SubagentTool::new(` single-source guardrail (`anti_drift_guardrails.rs:2778`): keep `SubagentTool::new(` exclusively in `AgentSession::build_subagent_tool` (`agent_session/tools.rs`).

**Interfaces:**
- Consumes: None.
- Produces:
  - `CachedWalkEntry { rel_str: String, rel_lower: String, file_name_start: usize }` (internal)
  - `connect_server_internal` taking precomputed `roots: &[McpRoot]`
  - `SessionInitOptions::defer_system_prompt` (already exists) extended so initial `SubagentTool` attachment also completes once in `finish_bootstrap_system_prompt()` (or dedicated `defer_subagent_init: bool` wired cleanly in `bootstrap.rs`).

- [ ] **Step 1: Write failing unit tests**

1. In `crates/mehh-coding-agent/src/session/tests.rs`: `list_sessions_handles_large_tool_result_subsequent_rename_branch_and_reordered_keys` — write a `.jsonl` with a >100 KiB `ToolResult` line containing multi-byte UTF-8 (Vietnamese text) straddling byte 512, followed by a `session_info` rename, a reordered-key entry (`{"message":...,"type":"message","id":"x","parentId":"y"}`), a trailing `PersistedBranchSelection`, and a truncated/corrupt trailing line; assert `list_sessions_in_dir` does not panic, ignores the corrupt trailing line, and returns exact `entry_count`, renamed `name`, and `first_prompt`.
2. In `crates/mehh-coding-agent/src/file_complete.rs`: `cached_walk_entry_file_name_slice_matches_nested_and_root_paths` — verify root file (`"Cargo.toml"`) and nested file (`"src/nested/Mod.rs"`) match `file_name` prefix queries identically.
3. In `crates/mehh-coding-agent/src/agent_session/tests.rs` & `bootstrap.rs`: `bootstrap_with_mcp_or_codemode_does_not_build_subagent_before_finish_when_deferred` — verify `refresh_subagent_tool_only()` is a no-op when `"subagent"` is absent from `self.tools`, and after `bootstrap_session` with `--codemode` calls `finish_bootstrap_system_prompt()`, `"subagent"` is built with final MCP/codemode child tools AND `session.codemode_tool()` backing tools include `"subagent"`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib list_sessions_handles_large_tool_result`
Expected: FAIL (new test not yet added / verify assertions).

- [ ] **Step 3: Implement R7 + Q4-`mcp_manager` changes**

1. `session/storage.rs::list_sessions_in_dir`:
   - Use `BufReader::with_capacity(64 * 1024, file)`.
   - After `first_prompt.is_some()`: only enter the fast prefix scanner when `trimmed.len() > 4096` (so short malformed `{...}` lines still go through `serde_json::from_str::<FastSessionLine>(trimmed)` and are rejected instead of miscounted into `entry_count`). NEVER slice `&trimmed[..512]` at an arbitrary byte offset! Require `trimmed.starts_with('{') && trimmed.ends_with('}')`, compute a UTF-8 char-boundary end (`let mut end = trimmed.len().min(512); while end > 0 && !trimmed.is_char_boundary(end) { end -= 1; }`) or scan `trimmed.as_bytes()`, omit $O(N)$ `trimmed.contains(...)` scans (`PersistedBranchSelection::parse` already ran at `storage.rs:202`), parse leading `"id"`, `"parentId"`, `"type"` from the bounded prefix, and fall back to `serde_json::from_str::<FastSessionLine>(trimmed)` whenever `"type" == "session_info"`, any required field is missing, or `"id"`/`"parentId"` contains `'\\'`.
2. `mcp_manager.rs`:
   - Replace `L322-323` `.expect("srv.allowed_domains=Some produces Some")` by extracting a non-`Option` helper `build_allowed_domains_sandbox_config(domains: &[String]) -> SandboxConfig` shared by both arms (zero recursion, zero `.expect()`).
   - Compute `roots: Arc<Vec<McpRoot>>` once via `tokio::task::spawn_blocking` (only when `!enabled.is_empty()`) before `join_all` in `connect_with_configs_and_sandbox_state` (and in reconnect helpers), passing `roots: &[McpRoot]` into `connect_server_internal`.
   - Wrap `load_mcp_configs_with_trust` in `tokio::task::spawn_blocking` inside `reload_configs_from_disk`, `connect_from_configs_with_trust`, and `connect_from_configs_with_sandbox_state`.
3. `file_complete.rs`: replace `file_name_lower: String` in `CachedWalkEntry` with `file_name_start: usize` (`rel_lower.rfind('/').map_or(0, |i| i + 1)`) and read `&entry.rel_lower[entry.file_name_start..]` in `filter_walk_entries` (`L256`).
4. `agent_session/tools.rs`, `agent_session/mod.rs`, `mehh-cli/src/bootstrap.rs`:
   - In `refresh_subagent_tool_only()` (`tools.rs:378-387`), early-return immediately if `!self.tools.iter().any(|t| t.name() == "subagent")`.
   - When `defer_system_prompt == true` and `!skip_default_tools`, defer building the initial `"subagent"` tool until `finish_bootstrap_system_prompt()` (`mod.rs:1565`): insert `"subagent"` before `"todo"` (matching `mod.rs:644-646`) AND refresh `CodemodeTool` (`if let Some(ref codemode) = self.codemode_tool { codemode.replace_tools(self.codemode_backing_tools()); }`). Track `deferred_default_subagent: bool` on `AgentSession` and clear it in all explicit tool-replacement setters (`set_tools`, `set_tools_with_filter`, `set_subagent_child_tools`, etc.) so `bootstrap_session` builds `SubagentTool` once with the final API key and MCP/codemode child tools.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-coding-agent --lib session::tests; cargo test -p mehh-coding-agent --lib mcp_manager; cargo test -p mehh-coding-agent --lib file_complete; cargo test -p mehh-cli --bin mehh bootstrap; cargo test -p mehh-cli --test anti_drift_guardrails; cargo test -p mehh-cli --test workspace_guardrails; cargo clippy --no-deps -p mehh-coding-agent -p mehh-cli --lib --bins -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings, zero production `.expect(` in `mcp_manager.rs`.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(startup): fast-scan session list, batch MCP roots/spawn_blocking, shrink file_complete cache, and deduplicate SubagentTool init`, then run `/requesting-code-review`.
