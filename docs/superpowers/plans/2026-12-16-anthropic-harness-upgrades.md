# Anthropic Harness & Retrieval Upgrades Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Implement the verified, high-ROI Anthropic research upgrades across MCP deferral, contextual BM25 retrieval, tool ergonomics, post-compaction working-set re-hydration, progressive skill loading, prompt-injection defense, tool input examples, and long-running/auto-mode harness workflows.

**Architecture:** Organize into two phases of 9 independently testable TDD tasks: Phase A (Tasks 1–5 + Task 9) delivers zero-extra-LLM-cost improvements to token efficiency, retrieval accuracy, `fastsh`-inspired shell/web distillation & fast paths, and skill/context ergonomics; Phase B (Tasks 6–8) adds untrusted-output prompt-injection defense, `input_examples` on `ToolDefinition`/`AgentTool`, `/handoff` + `.mehh/features.json` long-running session harness, Level 1 TS/Go checks, `planner`/`evaluator` subagents, and an opt-in Two-Stage Transcript Classifier for `PermissionMode::Auto`.

**Tech Stack:** Rust workspace (`mehh-ai`, `mehh-agent`, `mehh-mcp`, `mehh-tools`, `mehh-coding-agent`), Tokio, Serde, PowerShell 5.1 / `fastsh`.

**Spec:** Verified Anthropic research gap analysis against `d:\Mehhcode` (`HEAD = 30c70ba`), sequenced to land cleanly after the Parts 4–10 Remediation Plan.

---

## Already-Implemented Exclusions (Do Not Duplicate)

Verified directly on `HEAD = 30c70ba`:

- **KV-cache-invariant deferred MCP tools (`ATU-2`):** `enable_deferred_mcp_tools` (`agent_session/tools.rs:99-121`) already uses `ToolSearchTool::new_cache_invariant` + `DeferredCallTool`, keeping top-level `tools` immutable mid-turn.
- **Okapi BM25 in `tool_search.rs` & `session_search.rs` (`CR-3` base):** Both already use `Bm25Index` (`k1=1.2, b=0.75`); only heading/session metadata enrichment is needed.
- **Epoch observation masking for 4–12 KiB outputs (`CE-2`):** `plan_epoch_observation_masking` (`compaction.rs:1181-1390`) already masks outputs `>= 1,500` chars older than 4 turns above the 68%/75% adaptive threshold.
- **Skills Tier 1 metadata-only prompt injection:** `skills.rs:263-286` already injects only `<available_skills><skill name="..." location="...">description</skill></available_skills>`.
- **Local codebase vector DB & local file PTC:** Explicitly excluded — MehhCode already uses just-in-time `find`/`grep`/`read`/`analyze` and sandboxed `bash`/`powershell`.

## Global Constraints

- Workspace Clippy denies `unwrap_used`, `expect_used`, `panic`, and `await_holding_lock` in non-test code.
- Never place dynamic per-turn data (`<recent_files>`, `[meter: ...]`, `<working_checklist>`) into `system_prompt` — always inject at the tail context to preserve KV prompt cache.
- Keep `.agents/wiring_manifest.json` (`tracked_registries`, `sibling_families`, `ai_providers`) and `anti_drift_guardrails.rs` in sync whenever adding a workspace meta-tool (`load_skill`) or editing `mehh-ai` providers.
- Do not add or bump `Cargo.toml` dependencies.
- Never break existing headless `--permission-mode auto` default behavior (`PermissionMode::Auto` classifier must be opt-in or explicitly configured).

## Review Focus

1. `McpServerConfig` `deferLoading: Some(false)` or `alwaysLoadTools` must be clamped both when `!self.trusted` (global config / direct policy, noting `load_mcp_configs_from_paths` at `config.rs:457` already skips `.mehh/mcp.json` when `!trusted`) AND for **trusted** project overrides so project config cannot weaken global `deferLoading: true -> false` or bypass eager-schema token budgets (Task 1).
2. Renaming MCP spill files to `<slug>-<short_id>.<ext>` must update `cleanup_old_mcp_outputs_with_cutoff` (`tool_adapter.rs:49`) to clean both legacy `mcp-output-*` and new slugged files without leaking disk space (Task 3).
3. Post-compaction `<recent_files>` re-hydration must gate on `trusted` / `PathPolicy` / `SandboxConfig` and skip deleted/binary files gracefully without failing the turn (Task 4).
4. `load_skill` must strictly confine reads to registered `skill.base_dir` paths (preventing arbitrary `.mehh/` reads of `auth.json` or `settings.json`) and must be registered in `.agents/wiring_manifest.json` `workspace_meta_tools` (Task 5).
5. `anthropic.rs` must gate `"input_examples"` serialization (and any required beta header) on `is_official_host` so third-party OpenAI/Anthropic-compatible proxies do not reject unknown tool fields (Task 6).
6. `web_fetch` 1h cache hits MUST re-validate the entire stored redirect chain against the active `SandboxUrlPolicyChecker` / `SandboxConfig` before returning cached content (never leaking cached data after `/sandbox network off` or domain deny), and the `bash` in-process micro-command fast path MUST reject all shell metacharacters/`$VAR`/redirects/protected paths and fall back to the real sandboxed shell on any doubt (Task 9).

## File Map

- Create: `crates/mehh-coding-agent/src/load_skill.rs` (or `skills.rs` tool module) — read-only `load_skill` tool (Task 5).
- Modify: `crates/mehh-mcp/src/config.rs`, `crates/mehh-mcp/src/tool_adapter.rs` — `deferLoading`/`alwaysLoadTools`, compact `list_mcp_resources*`, semantic spill filenames (Tasks 1, 3).
- Modify: `crates/mehh-coding-agent/src/mcp_manager.rs`, `crates/mehh-coding-agent/src/agent_session/tools.rs`, `crates/mehh-coding-agent/src/agent_session/mod.rs`, `crates/mehh-coding-agent/src/lib.rs`, `crates/mehh-coding-agent/src/interactive/commands/mod.rs`, `crates/mehh-coding-agent/src/interactive/events/mod.rs`, `crates/mehh-coding-agent/src/interactive/events/signals.rs`, `crates/mehh-coding-agent/src/interactive/events/tasks.rs`, `crates/mehh-coding-agent/src/interactive/tests.rs`, `crates/mehh-cli/src/bootstrap.rs` — dual-threshold MCP deferral, `sync_mcp_tools_with_policy` wiring & per-server clamping (Task 1).
- Modify: `crates/mehh-tools/src/web/native/rank.rs`, `crates/mehh-tools/src/web/native/mod.rs`, `crates/mehh-coding-agent/src/session_search.rs` — heading-stack Contextual BM25, query-aware RRF tie-break, session/heading chunk context (Task 2).
- Modify: `crates/mehh-tools/src/grep.rs`, `crates/mehh-tools/src/find.rs`, `crates/mehh-tools/src/web/output.rs`, `crates/mehh-tools/src/web/fetch_tool.rs`, `crates/mehh-tools/src/web/search_tool.rs`, `crates/mehh-tools/src/edit.rs`, `crates/mehh-tools/src/apply_patch/tool.rs` — `output_mode`, truncation hints, semantic spill names, description/guidance polish, plus `web_fetch` structural map + 1h cache drill-down (Tasks 3, 9).
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs`, `crates/mehh-coding-agent/src/agent_session/compaction.rs` (`apply_prepared_compaction_async`) — `<recent_files>` LRU tracking & post-compaction tail re-hydration (Task 4).
- Modify: `crates/mehh-coding-agent/src/skills.rs`, `crates/mehh-coding-agent/src/system_prompt.rs`, `crates/mehh-coding-agent/src/tool_inspection.rs`, `.agents/wiring_manifest.json` — `load_skill` wiring & `scripts/` guidance (Task 5).
- Modify: `crates/mehh-ai/src/types.rs`, `crates/mehh-ai/src/anthropic.rs`, `crates/mehh-ai/src/openai.rs`, `crates/mehh-ai/src/openai_responses.rs`, `crates/mehh-ai/src/stream.rs`, `crates/mehh-ai/src/validation.rs`, `crates/mehh-agent/src/types.rs` (`tool_to_definition`), `crates/mehh-tools/src/analyze.rs`, `crates/mehh-tools/src/undo_edit.rs`, `crates/mehh-coding-agent/src/audit.rs`, `crates/mehh-coding-agent/src/compaction.rs`, `crates/mehh-coding-agent/src/tool_search.rs` — `input_examples` + fallback description + prompt-injection probe/XML framing (Task 6).
- Modify: `crates/mehh-tools/src/core/shell.rs` (`run_program_sandboxed_with_env`, `compact` log folder, and read-only `Bash` micro-command fast path), `crates/mehh-coding-agent/src/interactive/commands/mod.rs`, `crates/mehh-coding-agent/src/session/storage.rs`, `crates/mehh-coding-agent/src/post_edit_check.rs`, `crates/mehh-coding-agent/src/subagent/mod.rs`, `crates/mehh-coding-agent/src/subagent/runner.rs`, `crates/mehh-coding-agent/src/subagent_lifecycle.rs`, `crates/mehh-coding-agent/src/agent_session/prompt.rs`, `crates/mehh-coding-agent/src/tool_inspection.rs`, `crates/mehh-coding-agent/src/settings.rs` — `/handoff`, `.mehh/features.json` + `.mehh/progress.log`, Level 1 `tsc`/`go vet`, `planner`/`evaluator` roles, opt-in async Two-Stage Auto Mode classifier, and shell fast path / compact mode (Tasks 7, 8, 9).

---

### Task 1 (Phase A): Dual-Threshold MCP Deferral & Per-Server `deferLoading` / `alwaysLoadTools` (`ATU-1`)

**Files:**
- Modify: `crates/mehh-mcp/src/config.rs:11-44, 157-193, 466-508, 556-1020`
- Modify: `crates/mehh-coding-agent/src/mcp_manager.rs:1616-1937`
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:166`
- Modify: `crates/mehh-coding-agent/src/agent_session/tools.rs:38-84`
- Modify: `crates/mehh-coding-agent/src/lib.rs:661`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/mod.rs:400-416, 1739`
- Modify: `crates/mehh-coding-agent/src/interactive/events/mod.rs:298-305, 608, 615`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:1682`
- Modify: `crates/mehh-coding-agent/src/interactive/events/tasks.rs:1110, 1160`
- Modify: `crates/mehh-coding-agent/src/interactive/tests.rs:8529, 8537, 9071, 9320`
- Modify: `crates/mehh-cli/src/bootstrap.rs:513`

**Interfaces:**
- Produces: `McpServerConfig { ..., pub defer_loading: Option<bool>, pub always_load_tools: Option<Vec<String>> }` (with snake_case serde aliases `defer_loading`, `always_load_tools`, matching `args` & `allowed_domains`), `McpDeferralPolicy`, `sync_mcp_tools_with_policy(...)`, `pub const DEFERRED_MCP_TOOL_COUNT_THRESHOLD: usize = 10`, `pub const DEFERRED_MCP_TOOL_TOKEN_THRESHOLD: usize = 10_000` (keep `DEFERRED_MCP_TOOL_THRESHOLD` aliased or update `lib.rs:661`).

- [ ] **Step 1: Write failing tests**
  - In `crates/mehh-coding-agent/src/agent_session/tests.rs`:
    1. `mcp_deferral_triggers_on_token_budget_even_below_10_tools` — 6 heavy MCP tools totaling `> 10_000` estimated tokens trigger `enable_deferred_mcp_tools`.
    2. `mcp_deferral_scopes_per_server_and_clamps_untrusted_or_weakening_overrides` (Review Focus #1) — when total budget is NOT exceeded and only Server A sets `deferLoading: true`, only Server A's tools enter `DeferredToolCatalog` (Server B stays eager); trusted project override `alwaysLoadTools: Some([])` clears/tightens global `alwaysLoadTools`, while `deferLoading: false` / `alwaysLoadTools` cannot weaken global `deferLoading: true` or bypass eager token caps (and `!self.trusted` ignores them).
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib mcp_deferral_triggers_on_token_budget`
  - Expected: FAIL (hardcoded `DEFERRED_MCP_TOOL_THRESHOLD = 20` only checks count).
- [ ] **Step 3: Implement dual-threshold deferral and config wiring**
  - Add `defer_loading: Option<bool>` and `always_load_tools: Option<Vec<String>>` (with `#[serde(default)]` and snake_case serde aliases `defer_loading`, `always_load_tools`, matching `args`/`allowed_domains` so `None` inherits global while `Some([])` disables/tightens global `alwaysLoadTools`; trim and reject empty strings in `validate_mcp_config_file`) to `McpServerConfig` and `merge_server_config` (`L157-193`) / `load_mcp_configs_from_paths` (`L466-508`, noting `L457` already skips `.mehh/mcp.json` when `!trusted`) in `mehh-mcp/src/config.rs`, preventing trusted project configs from weakening global `deferLoading: true -> false` or bypassing eager token caps; update existing `McpServerConfig { ... }` test literals in `config.rs`, `mcp_manager.rs`, and `interactive/tests.rs:8529, 8537, 9071, 9320`.
  - Resolve `deferLoading` / `alwaysLoadTools` inside `McpManager` when constructing `McpAgentTool` (where raw `server_name`, `tool_info.name`, and emitted `agent_tool.name()` are all known, avoiding `"__"` splitting bugs on sanitized `-`/`.` or >64-char hashed names) and key `McpDeferralPolicy` by exact `agent_tool.name()` (with prefix fallback only for synthetic unit-test tools). Thread `sync_mcp_tools_with_policy` / `enable_mcp_tools_with_policy` across all callers (`bootstrap.rs:513`, `commands/mod.rs:400-416, 1739`, `events/mod.rs:298-305, 608, 615`, `signals.rs:1682` `apply_mcp_refresh_report`, `events/tasks.rs:1110, 1160`), storing the policy on `AgentSession`.
  - In `agent_session/tools.rs::apply_mcp_tools`: (a) when global threshold (`mcp_server_tool_count >= 10 || estimate_tool_definitions_tokens(&mcp_defs) > 10_000`) is exceeded, defer all MCP tools except `alwaysLoadTools` (up to a strict token cap) and trusted global servers with `deferLoading: Some(false)`; (b) when global threshold is NOT exceeded, defer **only** servers with `defer_loading == Some(true)` into `DeferredToolCatalog` without dragging other eager servers into deferral; ignore `deferLoading: false` and `alwaysLoadTools` whenever `!self.trusted`.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-mcp --lib config::tests` ; `cargo test -p mehh-coding-agent --lib mcp_deferral`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-mcp/src/config.rs crates/mehh-coding-agent/src/mcp_manager.rs crates/mehh-coding-agent/src/agent_session/ crates/mehh-coding-agent/src/interactive/ crates/mehh-coding-agent/src/lib.rs crates/mehh-cli/src/bootstrap.rs`
  - `git commit -m "feat(mcp): add token-budget MCP deferral threshold and deferLoading/alwaysLoadTools"`

---

### Task 2 (Phase A): Heading-Stack Contextual BM25 & Query-Aware RRF Rerank (`CR-1`, `CR-2`)

**Files:**
- Modify: `crates/mehh-tools/src/web/native/rank.rs:311-377, 508-546, 688-765`
- Modify: `crates/mehh-tools/src/web/native/mod.rs:457`
- Modify: `crates/mehh-coding-agent/src/session_search.rs:364-414, 567, 612-662`

- [ ] **Step 1: Write failing tests**
  - In `crates/mehh-tools/src/web/native/rank.rs`:
    1. `extract_relevant_passages_preserves_h1_h2_h3_stack_and_bm25_length_norm` — a short, exact section under `## Auth > ### OAuth Tokens` outscores a noisy 1,000-word paragraph; heading-only keyword matches inherit parent heading context.
    2. `fuse_and_rank_tiebreaks_exact_error_code_or_crate_match_with_query` — `fuse_and_rank(hits, query, max_results)` promotes exact `title + snippet` lexical matches over equal-RRF generic hits.
  - In `crates/mehh-coding-agent/src/session_search.rs`: `session_search_indexes_role_title_and_spill_heading_context`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-tools --lib web::native::rank::tests` ; `cargo test -p mehh-coding-agent --lib session_search::tests`
  - Expected: FAIL.
- [ ] **Step 3: Implement heading-stack BM25 and contextual record headers**
  - Upgrade `extract_relevant_passages_scored` (`rank.rs`) from flat `current_heading` to an `(level, heading)` stack (`H1 > H2 > H3`), formatting single headings as `### H1` and nested stacks as `### H1 > H2 > H3` (preserving consecutive heading dedup asserted by `rank.rs:957, 1022`), scored with Okapi BM25 (`k1 = 1.2, b = 0.75`) using strictly positive IDF `((N - df + 0.5) / (df + 0.5) + 1.0).ln()` (never raw `ln((N - df + 0.5) / (df + 0.5))`, which goes negative when `df == N` on 1–2 block pages) + length normalization over `heading_stack + block` (removing the body-only `if unique_hits == 0` early return so heading-only matches score > 0 and `matched_query` stays accurate for `web/output.rs`).
  - Pass `query: &str` into `fuse_and_rank` (`rank.rs:311`) and apply a narrowly scaled, capped BM25 tie-break bonus (e.g., `0.003 * bm25 / (bm25 + 1.0)`) on `title + snippet` after RRF so it breaks ties without overriding multi-source RRF consensus (`+0.016`).
  - In `session_search.rs`, build the contextual index strings `[session_title | role | timestamp] text` **inside `SessionSearchCache` construction** (from Remediation Task 11, after `parse_session_file` finishes so late `SessionInfo` titles are included and `(path, mtime, len)` BM25 caching is preserved without rebuilding in `execute_search`), keeping `rec.text` clean for snippets and prepending nearest markdown heading to `chunk_spill_text` chunks.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-tools --lib web::native::rank::tests` ; `cargo test -p mehh-coding-agent --lib session_search::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-tools/src/web/native/ crates/mehh-coding-agent/src/session_search.rs`
  - `git commit -m "feat(retrieval): add heading-stack Contextual BM25, RRF query tie-break, and session chunk headers"`

---

### Task 3 (Phase A): `grep` `output_mode`, Compact MCP Resource Lists, Semantic Spill Names & Tool Guidance (`WT-1`, `WT-2`, `WT-3`)

**Files:**
- Modify: `crates/mehh-tools/src/grep.rs:297-332, 920-939`
- Modify: `crates/mehh-tools/src/find.rs` (truncation notice)
- Modify: `crates/mehh-mcp/src/tool_adapter.rs:49, 105-107, 960-1119, 2123-2161`
- Modify: `crates/mehh-tools/src/web/output.rs:165, 196, 377, 412, 451`
- Modify: `crates/mehh-tools/src/web/fetch_tool.rs` (thread URL slug into `write_spill_file`)
- Modify: `crates/mehh-tools/src/web/search_tool.rs:51-55`
- Modify: `crates/mehh-tools/src/edit.rs`, `crates/mehh-tools/src/apply_patch/tool.rs`

- [ ] **Step 1: Write failing tests**
  - In `grep.rs`: `grep_supports_files_with_matches_and_count_output_modes_and_narrowing_hints`.
  - In `mehh-mcp/src/tool_adapter.rs`:
    1. `list_mcp_resources_omits_null_fields_and_empty_errors_in_compact_json`.
    2. `cleanup_old_mcp_outputs_cleans_both_legacy_and_slugged_spill_files` (Review Focus #2: preserves `unrelated.txt` untouched).
  - In `web/output.rs`: `write_spill_file_uses_semantic_slug_and_short_id`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-tools --lib grep_supports_files_with_matches` ; `cargo test -p mehh-mcp --lib list_mcp_resources_omits_null`
  - Expected: FAIL.
- [ ] **Step 3: Implement `output_mode`, compact resource listing, semantic spill names, and guidance polish**
  - Add `output_mode: "content" | "files_with_matches" | "count"` (default `"content"`) to `GrepTool` and actionable `path`/`glob`/`output_mode` narrowing hints to `grep.rs` and `find.rs` truncation notices; in `output_mode = "count"`, workers must count **all** matching lines per file (`limit` caps returned files, never stopping mid-file on `remaining_limit`), whereas `"files_with_matches"` stops on the first match per file.
  - Switch `execute_mcp_resource_list` (`tool_adapter.rs:1105`) and the `project` closures of `ListMcpResourcesTool` (`L1185-1193`) & `ListMcpResourceTemplatesTool` (`L1260-1270`) to compact `serde_json::to_string`, omitting `null` optional fields and empty `"errors"`/`"nextCursors"` (verified 0 existing tests assert `nextCursor: null` or `"errors": []`).
  - Keep `convert_mcp_result_with_saver` backwards-compatible for existing tests and add `convert_mcp_result_with_saver_and_slug` passing `server_name`/`tool_name` to name MCP spill files `mcp-<slug>-<short_id>.<ext>` (sanitizing slug to `ascii_alphanumeric` + `-`/`_`, max `32..=40` chars, fallback `"output"`; updating `cleanup_old_mcp_outputs_with_cutoff` at `tool_adapter.rs:49` to `if !name_str.starts_with("mcp-")` and its unit test at `L2123-2163` so both legacy `mcp-output-*` and new `mcp-<slug>-*` are cleaned while `unrelated.txt` stays untouched); thread URL slug from `fetch_tool.rs` into `web/output.rs` `<slug>-<short_id>.<ext>` while keeping `pub fn format_fetch_content(content, extension)` backwards-compatible.
  - Add an explicit evergreen-docs negative guard to `WebSearchTool::description` (preserving `{year}` test at `search_tool.rs:226`) and sharpen `edit` vs `apply_patch` single-file vs multi-file atomic descriptions.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-tools --lib` ; `cargo test -p mehh-mcp --lib tool_adapter::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-tools/src/ crates/mehh-mcp/src/tool_adapter.rs`
  - `git commit -m "feat(tools,mcp): add grep output_mode, compact resource JSON, semantic spill names, and guidance polish"`

---

### Task 4 (Phase A): Post-Compaction `<recent_files>` Active Working Set Re-Hydration (`CE-1`)

**Files:**
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs` (LRU recent files state)
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:21-58, 711-727, 1152-1288`
- Modify: `crates/mehh-coding-agent/src/agent_session/compaction.rs:334` (`apply_prepared_compaction_async`)

**Interfaces:**
- Produces: `Arc<Mutex<RecentFilesTracker>>` (cap 5 entries, `<= 4 KiB` total manifest) on `AgentSession`, keyed by latest compaction entry ID (`last_hydrated_compaction_id: Option<String>`), injected as transient tail context via `config.prepare_request` (`AgentRequestUpdate::tail_replacement`, never in `system_prompt` and never persisted to JSONL).

- [ ] **Step 1: Write failing tests**
  - In `agent_session/tests.rs`:
    1. `post_compaction_rehydrates_top_5_recent_files_in_tail_context_only` — verify `<recent_files>` appears via `prepare_request` tail replacement after `apply_prepared_compaction_async` alongside `<working_checklist>` (without breaking `TrackedUserTail::matches_message` or duplicating `<working_checklist>`, and surviving retry if the first post-compaction request fails), capped at 5 LRU files, and `system_prompt` remains unchanged.
    2. `recent_files_rehydration_respects_path_policy_and_skips_deleted_or_binary_files` (Review Focus #3).
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib post_compaction_rehydrates_top_5`
  - Expected: FAIL.
- [ ] **Step 3: Implement LRU recent-file tracking and tail manifest re-hydration**
  - Record workspace-valid `read`/`edit`/`write`/`apply_patch` paths (with last touched line range or brief outline) in `Arc<Mutex<RecentFilesTracker>>` (5-entry LRU) on `AgentSession` during `after_tool_call` (compatible with `'static` closures in `agent_session/prompt.rs`), clearing it + `last_hydrated_compaction_id` on `/new` and session switch.
  - Set the pending `<recent_files>` re-hydration trigger (keyed by compaction entry ID) inside `apply_prepared_compaction_async` (`agent_session/compaction.rs:334`, and `apply_prepared_compaction` only if retained — NOT deleted `append_compaction_entry` or `src/compaction.rs::compact_with_provider`); inject `<recent_files>` via `config.prepare_request` (`AgentRequestUpdate::tail_replacement`, running `fs::metadata` / outline reads inside `tokio::task::spawn_blocking` like `moim_file_cache`), composing `<recent_files>` cleanly with `<working_checklist>` inside `TrackedUserTail` (`prompt.rs:21-52`, avoiding length mismatch on subsequent turns, keeping `<recent_files>` out of JSONL `new_messages`, and retaining it if the first post-compaction request errors/retries).
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib post_compaction_rehydrates`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/src/agent_session/`
  - `git commit -m "feat(context): re-hydrate top-5 recent_files manifest at tail after compaction"`

---

### Task 5 (Phase A): Progressive Skills Tier 2 (`load_skill`) & Tier 3 (`scripts/`)

**Files:**
- Create: `crates/mehh-coding-agent/src/load_skill.rs`
- Modify: `crates/mehh-coding-agent/src/lib.rs`
- Modify: `crates/mehh-coding-agent/src/skills.rs`
- Modify: `crates/mehh-coding-agent/src/system_prompt.rs:279-282`
- Modify: `crates/mehh-coding-agent/src/agent_session/tools.rs:129-142` (`build_subagent_tool`)
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:234, 753-759, 1424, 1923, 2172` (base meta-tool registration, web-tool order & `skills_handle` sync)
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:1136-1145` (`skills_dirty` reload)
- Modify: `crates/mehh-cli/src/bootstrap.rs:318-335, 386-387` (`should_include_meta`, `--no-skills`)
- Modify: `crates/mehh-coding-agent/src/subagent/mod.rs:455-490` (`filter_tools_for_mode`)
- Modify: `crates/mehh-coding-agent/src/tool_inspection.rs`
- Modify: `.agents/wiring_manifest.json` (`workspace_meta_tools`)

- [ ] **Step 1: Write failing tests**
  - `load_skill_reads_skill_md_and_references_within_skill_base_dir_only` (Review Focus #4: `load_skill("my-skill", Some("references/guide.md"))` succeeds even under `.mehh/skills/`, while `../hidden-skill/SKILL.md`, `../../settings.json`, `auth.json`, symlinks escaping `skill.base_dir`, binary/NUL files, oversized `> 64-100 KiB` files, and `disable_model_invocation: true` skills are rejected; standalone skill with `root_dir == None` allows only default `"SKILL.md"` -> `skill.file_path` and rejects arbitrary `resource`).
  - `load_skill_is_read_only_respects_skip_skills_and_updates_on_reload_and_memory_skill`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib load_skill`
  - Expected: FAIL.
- [ ] **Step 3: Implement `LoadSkillTool` and Tier 3 `scripts/` guidance**
  - Implement `LoadSkillTool` (`is_read_only() -> Some(true)`) backed by a mirrored `skills_handle: Arc<RwLock<Vec<Skill>>>` (keeping `pub skills: Vec<Skill>` on `AgentSession` and syncing via `sync_skills_handle(&self)` on init, `reload()` at `mod.rs:1923`, `reload_skills_after_write()` at `mod.rs:1424`, `skills_dirty` reload at `prompt.rs:1136-1145`, and `bootstrap.rs:386-387`).
  - Reject `skill.disable_model_invocation == true`, verify canonical `skill.base_dir` is inside `skill.root_dir` when `Some`, confine `resource` (and any symlink target) strictly within canonical `skill.base_dir` (NOT `skill.root_dir`), fail closed when `skill.root_dir.is_none()` (only default `"SKILL.md"` -> `skill.file_path`, rejecting arbitrary `resource`), apply `!is_protected_resolved_path` **only to the relative `resource` path** (never the full path containing `.mehh/skills/`), reject binary/NUL-byte files (`bytes.contains(&0)`), and cap read size (`64–100 KiB` UTF-8).
  - Register `load_skill` in `agent_session/mod.rs:753-759, 2172` and `bootstrap.rs:318-335` (`should_include_meta`) gated on `!skip_skills`, exclude/filter via `build_subagent_tool` (`tools.rs:129-142`) and `filter_tools_for_mode` (`subagent/mod.rs:455-490`), and register in `tool_inspection.rs` + `.agents/wiring_manifest.json` (`workspace_meta_tools`).
  - Update `system_prompt.rs` `<available_skills>` guidance to instruct the model to call `load_skill` for Tier 2 docs and execute bundled `scripts/` directly via sandboxed shell without loading script source into context.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib load_skill` ; `cargo test -p mehh-cli --test anti_drift_guardrails`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/ crates/mehh-cli/ .agents/wiring_manifest.json`
  - `git commit -m "feat(skills): add confined load_skill tool (Tier 2) and scripts/ execution guidance (Tier 3)"`

---

### Task 6 (Phase B): Prompt-Injection Probe (`audit.rs`) & `input_examples` (`ATU-3`)

**Files:**
- Modify: `crates/mehh-coding-agent/src/audit.rs:896-961`
- Modify: `crates/mehh-ai/src/types.rs:440-444`
- Modify: `crates/mehh-ai/src/anthropic.rs:500-575, 1072-1106, 4091` (plus ~20 `ToolDefinition` literals)
- Modify: `crates/mehh-ai/src/openai.rs:1909, 3327, 3746, 3825`, `crates/mehh-ai/src/openai_responses.rs:1516, 2675, 2931`, `crates/mehh-ai/src/stream.rs:310`, `crates/mehh-ai/src/validation.rs:738, 848`
- Modify: `crates/mehh-agent/src/types.rs:61-97`
- Modify: `crates/mehh-coding-agent/src/compaction.rs` (`estimate_tool_definitions_tokens`), `crates/mehh-coding-agent/src/tool_search.rs:477`
- Modify: `crates/mehh-tools/src/edit.rs`, `crates/mehh-tools/src/apply_patch/tool.rs`, `crates/mehh-tools/src/analyze.rs`, `crates/mehh-tools/src/undo_edit.rs`

- [ ] **Step 1: Write failing tests**
  - In `audit.rs`: `apply_after_tool_security_frames_untrusted_web_mcp_and_deferred_mcp_outputs_and_flags_injection_patterns`.
  - In `mehh-ai/src/anthropic.rs`: `anthropic_serializes_input_examples_only_on_official_host` (Review Focus #5: third-party proxy URLs omit `"input_examples"`).
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib apply_after_tool_security_frames` ; `cargo test -p mehh-ai --lib anthropic_serializes_input_examples`
  - Expected: FAIL.
- [ ] **Step 3: Implement untrusted output framing/probe and `input_examples` wiring**
  - In `audit.rs::apply_after_tool_security` (`L906-960`), wrap `updated_content.unwrap_or_else(|| after_ctx.result.content.clone())` *after* secret redaction and compute `let content_replaced = updated_content.is_some();` *after* framing (preserving `structured_content`), for `"web_fetch" | "web_search" | "read_mcp_resource" | "list_mcp_resources" | "list_mcp_resource_templates"`, `name.starts_with("mcp__")`, **and** `"call_deferred_tool"` (defense-in-depth alongside `agent_session/prompt.rs:647-661` unwrapping, checking `after_ctx.args.get("name")` starts with `"mcp__"` or framing all deferred MCP outputs) in `<untrusted_tool_output source="...">` framing (neutralizing closing tags case-insensitively with whitespace tolerance, e.g. `</UNTRUSTED_TOOL_OUTPUT >`) and emit an audit/warning annotation when prompt-injection heuristics match.
  - Add `pub input_examples: Vec<serde_json::Value>` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`) to `mehh_ai::ToolDefinition` (and derive `Default` or update all ~30 exhaustive struct literals across `anthropic.rs`, `openai.rs`, `openai_responses.rs`, `stream.rs`, `validation.rs`, `tool_search.rs`), wire `fn input_examples(&self) -> Vec<serde_json::Value> { Vec::new() }` on `AgentTool` via `crates/mehh-agent/src/types.rs:61-97` (`tool_to_definition`, the single conversion site used by `agent.rs` & `agent_loop.rs`), and populate 1–3 concise examples on `edit`, `apply_patch`, `analyze`, and `undo_edit`.
  - In `anthropic.rs:1086-1095`, explicitly emit snake_case `"input_examples"` (since `ToolDefinition` uses `rename_all = "camelCase"`) only when `is_official_host && !t.input_examples.is_empty()` (verify upstream Anthropic API docs at implementation time on whether a beta header is still required; if so, delegate `pub fn resolve_anthropic_beta_headers_for_context` (`L500`) to an internal helper or update all 3 call sites at `L558, L572, L4091`); for non-official-host `anthropic.rs`, `openai.rs`, and `openai_responses.rs`, append a concise 1–2 line `Examples:` summary to `description` when `!t.input_examples.is_empty()` so OpenAI/Gemini/OpenRouter/proxy models also benefit; count `tool.input_examples()` in `estimate_tool_definitions_tokens` (`compaction.rs:410`).
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-ai --lib` ; `cargo test -p mehh-agent --lib` ; `cargo test -p mehh-tools --lib` ; `cargo test -p mehh-coding-agent --lib audit::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-ai/ crates/mehh-agent/ crates/mehh-tools/ crates/mehh-coding-agent/`
  - `git commit -m "feat(security,ai): add untrusted-output injection probe and official-host input_examples"`

---

### Task 7 (Phase B): Long-Running Harness (`.mehh/features.json`, `/handoff`) & Level 1 `tsc`/`go vet`

**Files:**
- Modify: `crates/mehh-tools/src/core/shell.rs:1306` (`run_program_sandboxed_with_env`)
- Modify: `crates/mehh-coding-agent/src/interactive/commands/mod.rs` (`BUILTIN_SLASH_COMMANDS`)
- Modify: `crates/mehh-coding-agent/src/interactive/events/mod.rs`
- Modify: `crates/mehh-coding-agent/src/session/storage.rs`
- Modify: `crates/mehh-coding-agent/src/post_edit_check.rs:74-110, 751-870`

- [ ] **Step 1: Write failing tests**
  - `handoff_command_spawns_child_session_with_parent_link_and_clean_seed` — `/handoff` creates a child session (`SessionHeader.parent_session` set to `file_path` when `header_persisted`, else `session_id`) seeded with `MOIM.md`, `.mehh/features.json` (if present), `.mehh/progress.log` tail, and `git status` (gated on `session.trusted`).
  - `post_edit_check_level1_precheck_and_command_selection_includes_tsc_and_go_vet`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib handoff_command` ; `cargo test -p mehh-coding-agent --lib post_edit_check`
  - Expected: FAIL.
- [ ] **Step 3: Implement `/handoff` and Level 1 TS/Go checks**
  - Add `new_child_session(&mut self)` in `session/storage.rs` (checking `self.header_persisted` before using `file_path` as `parent_session`; if `!self.header_persisted` due to lazy `new_session`, fall back to `Some(self.session_id().to_string())` so `parent_session` never points to a non-existent `.jsonl`); implement `/handoff` + `BUILTIN_SLASH_COMMANDS` & autocomplete registration using `finish_interactive_session_switch(session, state).await` + `sync_state_from_session(state, session)` (matching `/new`), seeding via `SessionEntryKind::BranchSummary` / `CustomMessage` (not bare `Message::User`), gating `.mehh/features.json`, `.mehh/progress.log`, `MOIM.md`, and `git status --porcelain` (`5s` timeout, `Stdio::null()`, `<= 4 KiB` output cap) on `session.trusted` with symlink + size caps, and running all fs/git work inside `tokio::task::spawn_blocking` / async `tokio::process::Command`.
  - Add `run_program_sandboxed_with_env` in `crates/mehh-tools/src/core/shell.rs` (extending `run_program_sandboxed` at `L1306` which currently hardcodes `extra_env: Vec::new()`), and expand `post_edit_check.rs` Level 1 (`level1_precheck_allowed` at `L74-110` + `check_level1_batch`): for `.ts`/`.tsx`/`.mts`/`.cts`, invoke `node` + `node_modules/typescript/bin/tsc` (`--noEmit`) directly (never `node_modules/.bin/tsc.cmd` directly via `CreateProcessW`, avoiding `ERROR_BAD_EXE_FORMAT` 193 and `cmd.exe` quoting hazards on Windows & Unix); for `.go`, pass `GOPROXY=off`, `GOTOOLCHAIN=local`, and a writable temp `GOCACHE` via `run_program_sandboxed_with_env` and scope `go vet` to the modified file's package directory (`./<pkg_dir>`) rather than always `./...`, gated by `SandboxConfig` and `NeverAllow` rules (`"tsc --noEmit"`, `"go vet"`).
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-tools --lib core::shell::tests` ; `cargo test -p mehh-coding-agent --lib interactive::tests` ; `cargo test -p mehh-coding-agent --lib post_edit_check::tests` ; `cargo test -p mehh-cli --test anti_drift_guardrails`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-tools/src/core/shell.rs crates/mehh-coding-agent/src/interactive/ crates/mehh-coding-agent/src/session/ crates/mehh-coding-agent/src/post_edit_check.rs`
  - `git commit -m "feat(harness): add /handoff clean child-session reset and Level 1 tsc/go vet checks"`

---

### Task 8 (Phase B): `planner` / `evaluator` Subagent Modes & Opt-In Two-Stage `Auto` Mode Classifier

**Files:**
- Modify: `crates/mehh-coding-agent/src/subagent/mod.rs:255, 389-493, 717, 741-760, 834`
- Modify: `crates/mehh-coding-agent/src/subagent/runner.rs:50-82, 562-575, 634-641, 828`
- Modify: `crates/mehh-coding-agent/src/subagent_lifecycle.rs:176-184, 240-295`
- Modify: `crates/mehh-coding-agent/src/tool_inspection.rs:1961-2001, 2678, 2823-2936`
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs`, `crates/mehh-coding-agent/src/agent_session/prompt.rs:534, 562`
- Modify: `crates/mehh-coding-agent/src/settings.rs:645-678` (opt-in `auto_mode_classifier: Option<bool>`)

- [ ] **Step 1: Write failing tests**
  - In `subagent/`: `subagent_supports_planner_and_evaluator_modes_scope_paths_and_disk_artifact` — verifies `planner` (read-only + Sprint Contract, lead preference), `evaluator` (read-only + `bash`/`powershell` excluding `write`/`edit`/`apply_patch`/`undo_edit`, serialized with `local_permits = 1`), `scope_paths`, `effort_tier`, `agent_store_dir(&cwd)/<id>/artifact.md` handoff pointer, and `prune_old_manifests` pruning matching `<id>/` dirs.
  - In `tool_inspection.rs` / `tests/test_tool_inspection.rs`: `auto_mode_classifier_when_enabled_flags_suspicious_egress_after_unlock_and_fails_closed_on_speculative_or_missing_aux_while_default_headless_auto_remains_unchanged`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib subagent::` ; `cargo test -p mehh-coding-agent --lib auto_mode_classifier`
  - Expected: FAIL.
- [ ] **Step 3: Implement `planner`/`evaluator` modes and opt-in async Two-Stage Auto Classifier**
  - Extend `SubagentTool` schema with optional `objective`, `scope_paths`, `effort_tier` (`quick`/`standard`/`deep`), and `planner` / `evaluator` modes across all dispatch sites (`subagent/mod.rs:255` `prefer_lead`, `L450-493` `filter_tools_for_mode`, `L717`/`L748-756` allowed modes, `L834` `local_permits = 1` for both `"coding"` and `"evaluator"`; `subagent/runner.rs:634-641` `LeadWorkerManager` dispatch), routing artifacts via `crate::subagent_lifecycle::agent_store_dir(&self.cwd)`, extending `prune_old_manifests` (`subagent_lifecycle.rs:240-295`) to safely delete `<agent_id>/` artifact dirs, and forwarding any new `SubagentTool` field in `SubagentTool::clone_for_child`.
  - Add `pub auto_mode_classifier: Option<bool>` (default `false`) to `Settings`, wire it in `SettingsManager::merge` (no `..` shorthand), read `.auto_mode_classifier` outside `settings.rs` (satisfying `anti_drift_guardrails.rs:2037-2133`; `SETTING_SPECS` / `wiring_contracts.rs` only enforce keys registered in `canonical_setting_key`, so keep it internal unless intentionally exposed in `/settings`, in which case update `SettingId`, `SETTING_SPECS`, and `wiring_contracts.rs` in lockstep), and clamp untrusted/project `autoModeClassifier: false` in `SettingsManager::try_load_from_paths` when global is `true`.
  - Share `Arc<RwLock<Option<AuxiliaryTarget>>>` between `AgentSession` and `ToolInspectionManager` (so `/reload`, `/settings`, `/logout`, and OAuth refresh propagate live to main session and `SubagentTool` children instead of snapshotting stale credentials), wire an async `Arc<dyn AutoModeClassifier>` trait invoked *after* `evaluate_sec_and_perm_only` drops `self.permission` `std::sync::Mutex` inside `ToolInspectionManager::inspect_and_authorize_cancellable` (`L2863`, called by `prompt.rs:534` & `subagent/runner.rs:828`, plus `inspect` at `L2678` for direct callers), skip the classifier for workspace-valid read-only tools (`is_read_only() == Some(true)` and valid under `PathPolicy`, activating only for shell, file mutation, network egress, MCP, and `subagent`), populate `ToolInspectionContext`'s bounded transcript field with **user messages + assistant tool-call intents only** (stripping untrusted `ToolResult` payloads so prompt injection cannot trick the classifier), thread `&CancellationToken` + hard per-stage timeouts (`10s` Stage 1, `15s` Stage 2), and return `None` (fail closed) from `inspect_speculative` (`L2823`) whenever `PermissionMode::Auto` has `auto_mode_classifier` enabled: Stage 1 fast 1-token `ALLOW`/`FLAG` check, Stage 2 CoT verification on `FLAG`, failing closed (`RequireApproval`/`Deny`) when opted-in and `auxiliary_model` is unconfigured, unauthenticated, cancelled, or times out.
- [ ] **Step 4: Run final crate & guardrail checks**
  - Run: `cargo clippy --no-deps -p mehh-coding-agent ; cargo test -p mehh-coding-agent --lib ; cargo test -p mehh-cli --test workspace_guardrails ; cargo test -p mehh-cli --test anti_drift_guardrails` (if `mehh.exe` is locked by a running session on Windows, use `--target-dir "$env:TEMP\mehh-verify"` and remove after; standalone `rustc --edition 2021 --test` applies only to `workspace_guardrails.rs` since `anti_drift_guardrails.rs` depends on `serde_json`).
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/src/subagent/ crates/mehh-coding-agent/src/subagent_lifecycle.rs crates/mehh-coding-agent/src/tool_inspection.rs crates/mehh-coding-agent/src/agent_session/mod.rs crates/mehh-coding-agent/src/agent_session/prompt.rs crates/mehh-coding-agent/src/settings.rs`
  - `git commit -m "feat(subagent,security): add planner/evaluator modes, disk artifacts, and opt-in Auto Mode classifier"`

---

### Task 9 (Phase A — Fast Tool Execution & Output Distillation, inspired by `fastsh`)

**Files:**
- Modify: `crates/mehh-tools/src/core/shell.rs:868-970` (`shell_tool_parameters`, `execute_shell_tool`, `compact` log folder, read-only `ShellKind::Bash` micro-command fast path; inherited automatically by `bash.rs` & `powershell.rs`)
- Modify: `crates/mehh-tools/src/web/fetch_tool.rs:106-345` (`WebFetchTool` bounded 1h TTL cache + `section`/`lines` drill-down parameters)
- Modify: `crates/mehh-tools/src/web/output.rs` (`--- map (L...) ---` structural heading map + section/line slicing)

**Interfaces:**
- Produces: optional `compact: bool` parameter on shared `shell_tool_parameters` (lockstep across `bash` and `powershell`); bounded `Arc<Mutex<WebFetchCache>>` (max 32 entries, 1h TTL, `<= 16 MiB` total RAM, storing `(source, content_type, content, checked_urls)`) + optional `section: String` / `lines: String` (`"A-B"`) parameters on `WebFetchTool`; `try_run_readonly_micro_command(...)` in `core/shell.rs`.

- [ ] **Step 1: Write failing tests**
  - In `crates/mehh-tools/src/core/shell.rs`:
    1. `shell_compact_mode_folds_cargo_compile_and_duplicate_chatter_while_preserving_errors_and_savings` — verifies `compact: true` collapses repetitive `Compiling`/`Checking`/duplicate lines, keeps all `error[...]`/failures/summary lines intact, runs *after* `redact_secrets`, and records accurate `sent_bytes`.
    2. `readonly_micro_command_fast_path_handles_safe_commands_and_falls_back_on_metachars_or_protected_paths` (Review Focus #6) — verifies `pwd`, `wc -l`, `head -n`, `tail -n`, `cat` on regular workspace files execute in-process without spawning `bash.exe` and skip `invalidate_workspace_index_for_path`, while pipes (`|`), redirects (`>`), `$VAR`, globs (`*`), symlinks escaping `PathPolicy`, and `.env`/`.ssh`/`.mehh` paths either reject fail-closed or fall back to the real sandboxed shell.
  - In `crates/mehh-tools/src/web/fetch_tool.rs` & `web/output.rs`:
    3. `web_fetch_caches_page_with_structural_map_and_revalidates_sandbox_policy_on_cache_hit` (Review Focus #6) — verifies long markdown/text pages (`> 8K` chars without `intent`/`section`/`lines`) return a compact `--- map (L...) ---` outline alongside the spill file, repeat calls with `section` or `lines: "A-B"` serve from cache without a second HTTP request, and switching sandbox to `NetworkMode::Off` or denying a redirect-chain domain blocks the cached hit.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-tools --lib shell_compact_mode` ; `cargo test -p mehh-tools --lib readonly_micro_command_fast_path` ; `cargo test -p mehh-tools --lib web_fetch_caches_page`
  - Expected: FAIL.
- [ ] **Step 3: Implement `compact` log folding, `web_fetch` 1h cache + structural map, and read-only micro-command fast path**
  - **A. `compact` build/test log folding (`core/shell.rs`):** Add optional `compact: bool` (default `false`) to `shell_tool_parameters` (`L868-887`, updating both `bash` & `powershell` in lockstep). In `execute_shell_tool` / `finalize_shell_tool_result`, after `clean_terminal_output` and `mehh_sandbox::redact_secrets`, fold repetitive build/test chatter (`Compiling `, `Downloading `, `Updating `, `Checking `, consecutive duplicate lines) while preserving every error/warning/failure/summary line, and update `sent_bytes` for `attach_context_savings_details`.
  - **B. `web_fetch` Structural Map + Policy-Checked 1h Cache (`web/fetch_tool.rs`, `web/output.rs`):** Add optional `section` (heading match) and `lines` (`"start-end"` 1-based inclusive range) to `WebFetchTool::parameters` (`L161-185`) and a bounded in-memory `Arc<Mutex<WebFetchCache>>` (32 entries, 1h TTL, `<= 16 MiB` total, keyed by `(normalized_url, format)` storing `(source, content_type, content, checked_urls)`). Run `normalize_and_validate_http_url` + policy check BEFORE cache lookup, and on cache hit re-validate **every** URL in `checked_urls` against active `SandboxUrlPolicyChecker` / `sandbox_ctx` (never leaking cached data across stricter `/sandbox` settings). When neither `intent`, `section`, nor `lines` is set and markdown/text length `> INTENT_EXTRACT_MIN_CHARS`, prepend a compact line-numbered heading map (`--- map (L...) ---`) to the inline preview while keeping disk spill intact.
  - **C. Read-only in-process micro-command fast path (`core/shell.rs`):** Gate strictly on `ShellKind::Bash` (never intercepting `ShellKind::PowerShell` aliases), zero shell metacharacters (`|`, `&`, `;`, `<`, `>`, `` ` ``, `$`, `(`, `)`, `\n`, `\r`, `*`, `?`, `[`, `]`, `~`, `=`, `\`), and a pure-read allowlist (`pwd`, `true`, `false`, `basename`, `dirname`, `echo` literal-only, `wc`, `head`, `tail`, `cat`). Validate every file operand through `crate::core::fs::resolve_read_path(cwd, arg, path_policy)` (40-hop symlink + `PathPolicy`), reject sensitive credential components (`.env`, `.ssh`, `.mehh`, etc.) by falling back/failing closed, apply `mehh_sandbox::redact_secrets` when `sandbox_cfg.redact_secrets` is true, populate `ShellOutcome.sandbox` accurately, and skip `invalidate_workspace_index_for_path(cwd)`. Fall back immediately to `run_shell_with_config_and_pool` for any unsupported flag, command, or syntax.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo clippy --no-deps -p mehh-tools ; cargo test -p mehh-tools --lib ; cargo test -p mehh-cli --test workspace_guardrails ; cargo test -p mehh-cli --test anti_drift_guardrails`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-tools/src/core/shell.rs crates/mehh-tools/src/web/fetch_tool.rs crates/mehh-tools/src/web/output.rs`
  - `git commit -m "perf(tools): add compact shell logs, web_fetch structural map/1h cache, and bash micro-command fast path"`
