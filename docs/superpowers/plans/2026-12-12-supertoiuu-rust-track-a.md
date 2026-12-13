# Mehhcode Rust Track A (Performance, Concurrency, Security & Hygiene) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Eliminate the highest-impact startup bottlenecks, per-turn/per-frame `O(n)` cloning/hashing, resource/temp-file leaks, and concurrency/security gaps across the 10-crate Rust workspace while preserving 100% identical outputs and CLI machine contracts.

**Architecture:** Track A strictly preserves lossless behavior: all CLI `--version`, `--list-models`, `-p`/`--mode text`, `--mode json`, and `--mode rpc` wire formats, exit codes, and security invariants stay byte-for-byte identical. Performance gains come from lazy session persistence + async disk flushes, non-blocking interactive MCP attachment, shared `ModelRegistry`/CoW catalog + coalesced system prompt construction, zero-clone fast paths in `transform_messages` / `prepare_request` / retry `Bytes`, `O(1)` TUI transcript revision caching, bounded tool allocations, RAII temp cleanup, and approved Cargo/CI/dump hygiene.

**Tech Stack:** Rust 2021 workspace (`crates/*`, 10 crates), `tokio` 1.x, `reqwest` 0.12 (`rustls-tls`), `crossterm` 0.28, `serde`/`serde_json`, `rquickjs` 0.9, Windows PowerShell 5.1.

**Spec:** Live `supertoiuu` 4-pillar audit @ commit `9ac0378` + `AGENTS.md` + `.agents/wiring_manifest.json`.

## Global Constraints

- Rust Edition 2021; target host runs Windows PowerShell 5.1 (chain commands with `;`, never `&&`; write UTF-8 without BOM).
- Zero `.unwrap()`, `panic!()`, `todo!()`, `unimplemented!()`, `dbg!()`, or `await_holding_lock` in non-test production code (`Cargo.toml:53-57`).
- Run targeted checks per task only: `cargo check --no-deps -p <crate>`, `cargo clippy --no-deps -p <crate> -- -D warnings`, `cargo clippy --no-deps -p <crate> --lib --bins -- -D clippy::unwrap_used -D clippy::panic`, and `cargo test -p <crate> --lib|--test <file>` (for `mehh-cli` run `--lib` and `--bin mehh`). Never run `cargo build --release` or full-workspace suites locally, and never share `CARGO_TARGET_DIR` across parallel subagents.
- Before editing shared types, traits, policies, or wire formats, search workspace callers (`rg`) and update sibling adapters listed in `.agents/wiring_manifest.json` in lockstep.
- Isolate `HOME`, `USERPROFILE`, `HOMEDRIVE`, `HOMEPATH`, and provider env vars behind `ENV_MUTEX`/`ENV_LOCK` with test `cwd` inside fake `home/.git`.
- Track A machine contracts locked at baseline `9ac0378` (`mehh --version` SHA-256 `d08cd9a19d1ed3e499f53e55be92d435b62e5dda3271a1944275d073dc918818`, `--list-models` SHA-256 `b97670a18ea7b7ba407375fabc0fa506ae86acd789dfc143dbd1d06d572a7021`, faux minimal text SHA-256 `5a6a28fc1600ea141d7b39125822c1d51fb166abe5628e7fc1f99a9b02f5d52c`, `--mode rpc get_state` SHA-256 `e824144f1b93b6d36c12b2262c53f27f69d41de036e7b377286dbf156f8bac93`) MUST remain identical after every batch.
- Gate #5 & #6 approvals already granted by user for Task 8 (`tracing` removal, `mehh-agent` `tokio` -> `[dev-dependencies]`, CI workflow tuning, `git rm --cached` on tracked dump files). **Note:** Task 4 (`bytes = "1"` in `[workspace.dependencies]` + `crates/mehh-ai/Cargo.toml`, matching existing `Cargo.lock:149`) and Task 7 (`"signal"` feature on `tokio` in `Cargo.toml:22`) modify `Cargo.toml` and require user Gate #5 sign-off before execution.

## Review Focus

1. **Lazy session + immediate `--name` / `--fork` / 0-turn exit:** Creating a lazy `SessionManager` via `create_default_file` / `create_file_in_dir` and immediately calling `set_session_name`, `fork_at`, or exiting with zero entries must persist header+entries atomically on first write/name and leave zero orphan empty `.jsonl` files on 0-turn exit (Task 1).
2. **Interactive prompt submitted before background MCP finishes:** User hits Enter while background `McpManager` startup connect is still in flight -> first turn cleanly awaits/syncs startup MCP attach before `prepare_prompt` without racing `set_tools` or leaking child processes on `Esc`/`Ctrl+C` (Task 2).
3. **Cross-model history + error images + live `MOIM.md` edits:** `transform_messages` `Cow` fast path and exclusive `prepare_request` tail update must still downgrade unsupported images, synthesize missing tool results for orphan calls, and pick up `MOIM.md` edits mid-session byte-for-byte identically (Task 4).
4. **In-place mutation of non-tail `TranscriptItem`:** Subagent child updates, tool execution progress/completion, compaction truncation, `/clear`, and session switches must bump `item_revisions` so `render_interactive_frame` never serves stale cached lines (Task 5).
5. **Concurrent config/auth/session writes & async write cancellation:** Simultaneous writes to `session.jsonl`, `settings.json`, `trust.json`, or `mcp-auth.json` on Windows must serialize cleanly without lost updates, enforce restricted `0600`/Windows DACL permissions, and leave zero `.tmp`/`.hop` files if `core/fs.rs` futures are dropped mid-`.await` (Tasks 1, 6, 7).

---

### Task 1: Lazy `SessionManager` File Creation, Single-Flush Header+Entries, File Lock & Async `spawn_blocking`

**Files:**
- Modify: `crates/mehh-coding-agent/src/session/storage.rs:453-670`
- Modify: `crates/mehh-coding-agent/src/session/mod.rs:1-40`
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:741-747,932-988`
- Modify: `crates/mehh-coding-agent/src/agent_session/compaction.rs:76-81`
- Test: `crates/mehh-coding-agent/src/session/tests.rs:605-740,1095-1324`

**Evidence:**
- Baseline benchmark (`9ac0378`): `faux` with `--no-session --no-mcp` takes `31.66 ms` median vs `220.29 ms` median with default session (`+188.63 ms` / `+596%`) due to `init_file_with_id` calling `write_file_atomic` (sync `create_dir_all`, Windows DACL, `sync_all`, rename) + `append_entries` `sync_all` (`storage.rs:453-475,572-623`).
- `crates/mehh-coding-agent/src/session/tests.rs:1098` (`create_file_with_id_writes_exact_header_id_and_preserves_open_file`) and `crates/mehh-cli/src/main.rs:1900` require `create_file_with_id` to write immediately on disk, whereas `create_default_file` / `create_file_in_dir` (`session/tests.rs:609,626,646,717,1289`, `interactive/tests.rs:3970,7181`) only assert state after `append_*` / `set_session_name` / `fork_at`.
- `append_entry`, `append_entries`, and `branch_from` (`storage.rs:537-667`) mutate `.jsonl` without an in-process or OS advisory lock.

**Consumers:**
- `crates/mehh-cli/src/main.rs:391,566,568` (`create_session_manager`, `resolve_session_manager`)
- `crates/mehh-coding-agent/src/session/mod.rs` (re-exports)
- `crates/mehh-coding-agent/src/interactive/commands/mod.rs` (`/new`, `/fork`, `/tree`, `/name`)
- `crates/mehh-coding-agent/src/interactive/tests.rs:3970,6207,7181`

**Interfaces:**
- Produces: `SessionManager::create_default_file` & `create_file_in_dir` (lazy `header_persisted: false`, eager path reservation `file_path() -> Some(&Path)`); `SessionManager::prepare_entries` / `write_prepared_entries_blocking` / `commit_prepared_entries` + `pub async fn finish_prompt_async` (`prompt.rs`) and `pub async fn apply_prepared_compaction_async` (`compaction.rs`), leaving sync `finish_prompt` and `apply_prepared_compaction` intact for sync callers and tests.

- [ ] **Step 1: Write failing tests in `crates/mehh-coding-agent/src/session/tests.rs`**

Add tests:
1) `create_default_file_is_lazy_until_first_entry_or_session_name` — calls `SessionManager::create_default_file(&ws)`, asserts `sm.file_path().is_some()` and `!sm.file_path().unwrap().exists()`, calls `append_message`, then asserts `file.exists()`, line 0 parses as `SessionHeader`, line 1 as `SessionEntry`, and `list_sessions(&ws)` returns `len == 1`.
2) `lazy_session_persists_on_set_session_name_and_skips_disk_on_zero_turn_drop` — verifies `set_session_name(Some("Renamed"))` materializes header + `SessionInfo` entry in one flush, and dropping an unused `create_default_file` leaves zero files on disk.
3) `create_file_with_id_remains_eager` — keeps existing assertion at `session/tests.rs:1098` intact.

- [ ] **Step 2: Run targeted tests to verify new lazy tests fail**

Run: `cargo test -p mehh-coding-agent --lib session::tests::create_default_file_is_lazy`
Expected: FAIL because `create_default_file` currently calls `init_file_with_id` eagerly.

- [ ] **Step 3: Implement lazy persistence + per-file locking in `storage.rs` and `spawn_blocking` in `prompt.rs` / `compaction.rs`**

1. Add `header_persisted: bool` to `SessionManager` and initialize it explicitly across ALL constructors (`new_session`, `open_existing_file`, `create_file_with_id`, `fork_at`, `load_existing_file`: `true`; `in_memory`, `create_default_file`, `create_file_in_dir`: `false`).
2. Add `init_lazy_with_id(file_path: PathBuf, cwd_buf: &Path, id: String) -> Self`; have `create_default_file` call `init_lazy_with_id` directly (instead of `Self::open_file`), keep `create_file_in_dir` calling `init_lazy_with_id`, and keep `create_file_with_id` and `open_file` eager (`init_file_with_id`). In `fork_at` (`storage.rs:763-815`), populate `parent_session` only when `self.header_persisted` is `true` (`None` if parent was never materialized).
3. Add `flush_new_file_with_entries(&mut self, entries: &[SessionEntry]) -> Result<()>` inside `storage.rs` that serializes header + all pending lines into one buffer and calls `crate::settings::write_file_atomic(path, buf.as_bytes(), true)?` (single `sync_all()` + restricted ACL), setting `self.header_persisted = true`. Call it on first `append_entry` / `append_entries` / `branch_from` when `!self.header_persisted && self.file_path.is_some()`.
4. Protect `append_entry`, `append_entries`, and `branch_from` with a bounded per-path lock (`acquire_bounded_file_lock` helper) + advisory lock before opening/appending.
5. Keep sync `finish_prompt` (`prompt.rs:741`) and `apply_prepared_compaction` (`compaction.rs:87`) intact for sync callers (`interactive/events/signals.rs:717,877,960,1042,1086,1160` and tests); split `SessionManager` persistence into `prepare_entries` -> `write_prepared_entries_blocking` -> `commit_prepared_entries`, add `pub async fn finish_prompt_async` / `pub async fn apply_prepared_compaction_async`, and invoke them from `prompt_with_content` (`prompt.rs:932-988`) and async `signals.rs` handlers so Tokio workers never block on `sync_all()`.

- [ ] **Step 4: Run targeted tests & clippy**

Run: `cargo test -p mehh-coding-agent --lib session::tests; cargo test -p mehh-coding-agent --lib agent_session::tests; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: All pass, zero warnings.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 1 diff**

---

### Task 2: Non-Blocking Interactive MCP Startup, Lazy `McpAuthStore`, Await Evicted `close()` & `StdioTransport` Drop/Temp Cleanup

**Files:**
- Modify: `crates/mehh-cli/src/bootstrap.rs:433-516`
- Modify: `crates/mehh-cli/src/main.rs:709-759`
- Modify: `crates/mehh-coding-agent/src/mcp_manager.rs:450-565,1095-1110,1390-1405,1680-1690`
- Modify: `crates/mehh-coding-agent/src/interactive/events/mod.rs:450-560`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs`
- Modify: `crates/mehh-mcp/src/transport.rs:484-499,1045-1069`

**Evidence:**
- `crates/mehh-cli/src/bootstrap.rs:433-456` awaits `McpManager::connect_from_configs_with_sandbox_state` before `run_interactive_mode_with_registry` paints frame 0 (`main.rs:719-732`).
- `crates/mehh-coding-agent/src/mcp_manager.rs:455-456` calls `McpAuthStore::try_new()` even when `configs.is_empty()` or zero enabled servers have `url.is_some()`.
- `mcp_manager.rs:1099-1103` & `1394-1398` spawn detached `tokio::spawn(async move { let _ = client.close().await; })` on eviction/reconnect instead of tracking them for `close_all()`.
- `crates/mehh-mcp/src/transport.rs:1045-1069` (`StdioTransport::drop`) omits `wait_job_empty_timeout(300)` + 5-retry `remove_dir_all` present in `close()` (`1290-1338`), and `prepare_mcp_sandbox_cwd` (`484-499`) never prunes stale `mehh-mcp-*` temp directories (`> 600s`, cf. `crates/mehh-sandbox/src/backend/seatbelt.rs:17-67`).

**Consumers:**
- `crates/mehh-cli/src/bootstrap.rs`, `crates/mehh-cli/src/main.rs`, `crates/mehh-coding-agent/src/interactive/events/{mod.rs,signals.rs}`, `crates/mehh-coding-agent/src/mcp_manager.rs`, `crates/mehh-mcp/src/transport.rs`.

**Interfaces:**
- Consumes: `McpManager::connect_from_configs_with_sandbox_state`.
- Produces: Lazy disk loading inside `McpAuthStore::try_new` / `try_with_path` (deferred until first `try_get`/`set`/`remove`/`list`); `McpManager::pending_closes: std::sync::Mutex<tokio::task::JoinSet<()>>` drained via `std::mem::take` and awaited in `close_all(&self)`; `run_interactive_mode_with_registry(..., mcp_manager: &mut Option<McpManager>, ...)` + `InteractiveState::mcp_connecting: bool` & `pending_startup_prompt`; `AgentSignal::StartupMcpConnected(anyhow::Result<McpManager>)`; `prune_stale_mcp_temp_dirs()` in `mehh-mcp/src/transport.rs`.

- [ ] **Step 1: Write failing unit/integration tests**

1. In `mcp_manager.rs` tests: `evict_clients_close_completes_before_close_all_returns` (verifying `close_all` awaits evicted clients' transport close) and `connect_from_configs_skips_auth_store_when_only_stdio_or_empty`.
2. In `mehh-mcp/src/transport.rs` tests: `prepare_mcp_sandbox_cwd_prunes_stale_mehh_mcp_dirs_older_than_10m`.
3. In `crates/mehh-coding-agent/tests/test_tui_headless_e2e.rs` (or `interactive/tests.rs`): `startup_mcp_signal_attaches_tools_after_first_frame_and_before_first_turn`.

- [ ] **Step 2: Run targeted tests to verify failure**

Run: `cargo test -p mehh-mcp --lib transport::tests::prepare_mcp_sandbox_cwd_prunes; cargo test -p mehh-coding-agent --lib mcp_manager::tests::evict_clients_close`
Expected: FAIL.

- [ ] **Step 3: Implement lazy `McpAuthStore`, tracked close `JoinSet`, `StdioTransport` drop/prune parity, and interactive background MCP attach**

1. In `mehh-mcp/src/oauth.rs` + `mcp_manager.rs`: make `McpAuthStore::try_new`/`try_with_path` lazy-load disk JSON on first `try_get`/`set`/`remove`/`list` (removing the pre-check disk read when 0 enabled HTTP/OAuth servers exist while keeping later `/mcp auth` & `/mcp reconnect` working). On `McpManager`, store `pending_closes: std::sync::Mutex<tokio::task::JoinSet<()>>`; inside `close_all(&self)`, swap out via `std::mem::take` into a local `JoinSet` *before* `.await` (preserving `&self` and satisfying `clippy::await_holding_lock`).
2. In `mehh-mcp/src/transport.rs`: extract shared helper `cleanup_sandbox_dir_with_retries(dir: &Path)` used by both `close()` and `Drop` (bounded retry + `wait_job_empty_timeout(300)`), and run one-time `OnceLock` `prune_stale_mcp_temp_dirs()` (`600s` max age) inside `prepare_mcp_sandbox_cwd`.
3. In `bootstrap.rs` / `main.rs` / `interactive/events/{mod.rs,signals.rs}`: change `run_interactive_mode_with_registry` to accept `mcp_manager: &mut Option<McpManager>` (so `main.rs:757` always calls `close_mcp` on the populated manager at exit). When `is_interactive && !args.no_tools && !args.no_mcp`, render frame 0 immediately with `state.mcp_connecting = true` (coordinated with Track B Task 3) and spawn `connect_from_configs_with_sandbox_state` on `background_tasks`. Do NOT block `events/mod.rs`'s `tokio::select!` on Enter: queue an early submission in `state.pending_startup_prompt` and dispatch it on `AgentSignal::StartupMcpConnected` (applying `codemode` if enabled) so `Esc`/`Ctrl+C` stays responsive; on early exit/quit while startup MCP is still connecting, await/close the startup task cleanly with a bounded timeout instead of blind `.abort()`. Non-interactive (`-p`, `--mode json`, `--mode rpc`) keeps existing `tokio::join!` await.

- [ ] **Step 4: Run targeted tests & clippy**

Run: `cargo test -p mehh-mcp --lib; cargo test -p mehh-coding-agent --lib mcp_manager::tests; cargo test -p mehh-coding-agent --test test_tui_headless_e2e; cargo test -p mehh-cli --bin mehh bootstrap::tests; cargo clippy --no-deps -p mehh-mcp -p mehh-coding-agent -p mehh-cli -- -D warnings`
Expected: All pass.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 2 diff**

---

### Task 3: Startup Deduplication (`ModelRegistry` Sharing/CoW + Coalesced `rebuild_system_prompt()`)

**Files:**
- Modify: `crates/mehh-coding-agent/src/models_config.rs:610-645,1035-1047,1233-1295`
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:470-645`
- Modify: `crates/mehh-cli/src/bootstrap.rs:350-505`
- Modify: `crates/mehh-cli/src/main.rs:655-690`

**Evidence:**
- `main.rs:659` loads `ModelRegistry::load_with_discovered_or_default(None, None)`, then `AgentSession::new_with_options` (`agent_session/mod.rs:509-510`) loads it a second time when `settings.worker_model` is set.
- `ModelRegistry::builtin_only()` / `load_with_path()` (`models_config.rs:610-645,1035-1047`) clones all 64+ `BUILTIN_MODELS` into a `Vec<Model>` even for `--list-models`, and `resolve()` scans linearly.
- `AgentSession::new_with_options` (`agent_session/mod.rs:638`) calls `rebuild_system_prompt()` even when `bootstrap_session` immediately follows with `set_tools_with_filter` (`350`), `--no-skills` (`376`), `enable_mcp_and_codemode` (`494`), and `set_subagent_with_child_tools_and_filter` (`498`).

**Consumers:**
- `crates/mehh-cli/src/{main.rs,bootstrap.rs}`, `crates/mehh-coding-agent/src/{agent_session/mod.rs,models_config.rs,interactive/commands/auth.rs,interactive/events/mod.rs}`.

**Interfaces:**
- Produces: `ModelRegistry::builtin_slice_iter()` / CoW overlay + `O(1)` lookup index (keeping `pub fn models(&self) -> &[Model]` or zero-regression accessors compatible with all callers); `SessionInitOptions { pub defer_system_prompt_build: bool, pub worker_model_resolved: Option<Option<(Model, Option<String>)>>, ... }`; `AgentSession::finish_bootstrap_system_prompt(&mut self)`.

- [ ] **Step 1: Write failing tests**

1. In `crates/mehh-coding-agent/src/models_config.rs` tests: `model_registry_index_matches_linear_resolution_for_aliases_and_overrides` (asserting exact parity with `--list-models` ordering and `resolve`/`resolve_exact` edge cases).
2. In `crates/mehh-coding-agent/src/agent_session/tests.rs`: `deferred_system_prompt_build_matches_eager_prompt_byte_for_byte`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib models_config::tests::model_registry_index_matches`
Expected: FAIL (`defer_system_prompt_build` / indexed lookup not yet implemented).

- [ ] **Step 3: Implement shared `worker_model` resolution, `O(1)` registry index / fast `--list-models`, and `defer_system_prompt_build`**

1. In `models_config.rs`: keep `BUILTIN_MODELS` zero-clone for `--list-models` via `ModelRegistry::iter_models(&self) -> impl Iterator<Item = &Model>` (or CoW overlay when no custom `models.json`/discovered entries exist) and add `HashMap<(String, String), usize>` lowercase `(provider, id)` index built once on load for `O(1)` `resolve_exact` / `resolve`.
2. In `SessionInitOptions` (`agent_session/mod.rs`): add `worker_model_resolved: Option<Option<(Model, Option<String>)>>` (populated in `bootstrap_session` from the already-loaded `model_registry` along with `reg.provider_api_key(&m.provider)`, where outer `Some` skips any second disk reload even when `Some(None)`) and add `system_prompt_deferred: bool` on `AgentSession` checked at the top of `rebuild_system_prompt()` (coalescing `new_with_options`, `set_tools_with_filter`, `--no-skills`, `enable_mcp_and_codemode`, and `configure_cli_subagent`), cleared and built once by `finish_bootstrap_system_prompt(&mut self)` at the end of `bootstrap_session`.

- [ ] **Step 4: Run targeted tests, clippy & verify `--list-models` SHA-256**

Run: `cargo test -p mehh-coding-agent --lib models_config::tests; cargo test -p mehh-coding-agent --lib agent_session::tests; cargo test -p mehh-cli --bin mehh; cargo clippy --no-deps -p mehh-coding-agent -p mehh-cli -- -D warnings`
Expected: All pass; `mehh --list-models` SHA-256 equals `b97670a18ea7b7ba407375fabc0fa506ae86acd789dfc143dbd1d06d572a7021`.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 3 diff**

---

### Task 4: Hot-Path Zero-Clone History & Provider Request Buffers

**Files:**
- Modify: `Cargo.toml` & `crates/mehh-ai/Cargo.toml` (declare `bytes = "1"`, matching `Cargo.lock:149`, pending Gate #5 approval)
- Modify: `crates/mehh-agent/src/agent.rs:252-290`
- Modify: `crates/mehh-agent/src/types.rs` (`PrepareRequestUpdate::tail_replacement`)
- Modify: `crates/mehh-agent/src/agent_loop.rs:277-305,622-635,858-1035`
- Modify: `crates/mehh-ai/src/transform_messages.rs:173-372`
- Modify: `crates/mehh-ai/src/{anthropic.rs,azure_openai.rs,bedrock.rs,google.rs,mistral.rs,openai.rs,openai_responses.rs}` (`ai_providers` sibling family)
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:445-570`

**Evidence:**
- `Agent::run_turn` (`agent.rs:274`) clones `self.messages`; `stream_assistant_response` (`agent_loop.rs:622-633`) clones `messages.to_vec()` and rebuilds `Vec<ToolDefinition>` every turn; `transform_messages` (`transform_messages.rs:173-372`) always allocates two full `Vec<Message>` clones even when zero messages need cross-model normalization.
- `prepare_request` (`prompt.rs:459-558`) runs `spawn_blocking(read_bounded_moim)` on every turn and triggers `Arc::make_mut(&mut ctx.messages)` full-history clone because `agent_loop.rs:280` holds a second `Arc` reference.
- All 7 `ai_providers` clone `body_bytes: Vec<u8>` on retry closures; `anthropic.rs:385-391` rebuilds `build_oauth_tool_name_maps` on every OAuth `tool_use` chunk.

**Consumers:**
- All callers of `transform_messages` across `mehh-ai` (`anthropic.rs`, `azure_openai.rs`, `bedrock.rs`, `google.rs`, `mistral.rs`, `openai.rs`, `openai_responses.rs`, `tests/provider_contracts.rs`), `AgentSession`, and `subagent/runner.rs`.

**Interfaces:**
- Produces: `pub fn transform_messages_cow<'a, F>(messages: &'a [Message], ...) -> std::borrow::Cow<'a, [Message]>` (keeping `transform_messages` compatible if exported); `PrepareRequestUpdate { pub tail_replacement: Option<Message>, ..Default::default() }` in `crates/mehh-agent/src/types.rs`; `bytes::Bytes` shared request body across all 7 `ai_providers`.

- [ ] **Step 1: Write failing tests**

1. In `crates/mehh-ai/src/transform_messages.rs` tests: `transform_messages_cow_borrows_unchanged_same_model_history` (asserts `matches!(out, Cow::Borrowed(_))` on clean same-model conversation, and `Cow::Owned` matches existing `transform_messages` output identically for cross-model images, error messages, and orphan tool calls).
2. In `crates/mehh-ai/src/anthropic.rs` tests: `oauth_reverse_tool_map_cached_on_stream_state_matches_uncached`.
3. In `crates/mehh-coding-agent/src/agent_session/tests.rs`: `prepare_request_updates_tail_without_cloning_prefix_and_caches_moim_mtime`.

- [ ] **Step 2: Run targeted tests to verify failure**

Run: `cargo test -p mehh-ai --lib transform_messages::tests::transform_messages_cow_borrows`
Expected: FAIL (`transform_messages_cow` not yet defined).

- [ ] **Step 3: Implement `transform_messages_cow`, cached `ToolDefinition` slice, exclusive tail `prepare_request`, `MOIM.md` `(mtime, len)` cache, `Bytes` retry body across 7 `ai_providers`, and Anthropic OAuth map cache**

1. Add `transform_messages_cow<'a, F>(...) -> Cow<'a, [Message]>` in `transform_messages.rs` with an `O(n)` pre-scan fast path (`needs_transform`): if no unsupported images, no cross-provider thinking/signatures, no error-message image stripping, and no orphan tool calls exist, return `Cow::Borrowed(messages)`. Call `transform_messages_cow` from all 7 `ai_providers` request builders.
2. In `agent_loop.rs` & `crates/mehh-agent/src/types.rs`: build `cached_tool_defs: Arc<[ToolDefinition]>` once per loop iteration set (invalidating only if dynamic tools change); keep `PrepareRequestContext` unchanged and add `pub tail_replacement: Option<Message>` (`Default` = `None`) to `PrepareRequestUpdate` (adding `..Default::default()` to existing struct literals). Return `tail_replacement: Some(new_tail)` from `prompt.rs`, and apply it in `agent_loop.rs` *after* `req_ctx` is dropped (`Arc::strong_count == 1`, zero prefix clone) while mirroring directly into `new_messages.last_mut()`.
3. In `prompt.rs`: stat `MOIM.md` `(modified, len)` before reading full file bytes in `prepare_request`, applying the git racy-clean rule (only trust a cached `(modified, len)` hit when `modified` is strictly older than `SystemTime::now() - Duration::from_secs(2)`).
4. Declare `bytes = "1"` (matching `Cargo.lock:149`) in root `Cargo.toml` and `crates/mehh-ai/Cargo.toml` (Gate #5); across all 7 `ai_providers` listed in `.agents/wiring_manifest.json`, convert `body_bytes` to `bytes::Bytes::from(body_vec)` before `send_with_retry_with_secrets` (zero `Vec<u8>` retry copy; `reqwest::Body::from(body_bytes.clone())` is `O(1)`).
5. In `anthropic.rs`: cache `oauth_reverse_tool_map` once in `AnthropicStreamState::set_declared_tools`.

- [ ] **Step 4: Run targeted tests & clippy**

Run: `cargo test -p mehh-ai --lib; cargo test -p mehh-ai --test provider_contracts; cargo test -p mehh-agent --lib; cargo test -p mehh-coding-agent --lib agent_session::tests; cargo clippy --no-deps -p mehh-ai -p mehh-agent -p mehh-coding-agent -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: All pass, zero warnings.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 4 diff**

---

### Task 5: TUI `O(1)` Transcript Revision Cache, Borrowing Context Tokens & Bounded Memory Maps

**Files:**
- Modify: `crates/mehh-coding-agent/src/interactive/state.rs:131-185,335-415,765-775`
- Modify: `crates/mehh-coding-agent/src/interactive/render.rs:1345-1380,2054-2135`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:191,229,292,398,433,454,932,1095,1569` (`191` invalidates context tokens; remaining 8 lines mutate `.items`)
- Modify: `crates/mehh-coding-agent/src/interactive/events/mod.rs:456,484-543`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/{mod.rs:559,auth.rs,settings_ui.rs:5-50}`
- Modify: `crates/mehh-coding-agent/src/session/storage.rs`
- Modify: `crates/mehh-coding-agent/src/{trust.rs:11-23,models_config.rs:10-22}`

**Evidence:**
- `render.rs:2106-2121` runs `hash_str_128(thinking)` + `hash_str_128(text)` / `hash_transcript_item(item)` over every historical `TranscriptItem` on every 80 ms frame and keypress.
- `render.rs:1364-1370` calls `build_context_messages()` (cloning all active messages) on `MessageEnd` just to estimate footer tokens.
- `TRUST_LOCKS`, `CONFIG_LOCKS`, `SETTINGS_LOCKS` grow unboundedly unlike `permissions.rs:11-28` (`MAX_PERMISSION_LOCKS = 128`).
- `events/mod.rs:484-485` runs `connected_providers_with_session` synchronously before frame 0.

**Consumers:**
- All 10 verified `.items` mutation sites in `crates/mehh-coding-agent/src/interactive/` (`commands/auth.rs`, `commands/mod.rs:559`, `events/signals.rs:229,292,398,433,454,932,1095,1569`, `state.rs:771`), `render.rs`, and `interactive/tests.rs`.

**Interfaces:**
- Produces: `InteractiveState::push_item(&mut self, item: TranscriptItem)`, `clear_items(&mut self)`, `truncate_items(&mut self, len: usize)`, `mutate_item_at(&mut self, idx: usize, f: impl FnOnce(&mut TranscriptItem))`, `mark_item_dirty(&mut self, idx: usize)`, `sync_item_revisions(&mut self)` + `CachedTranscriptEntry::item_rev: u64`; `SessionManager::estimate_context_tokens(&self, overhead: usize) -> u64`.

- [ ] **Step 1: Write failing tests**

1. In `crates/mehh-coding-agent/src/interactive/tests.rs`: `transcript_cache_hits_on_unchanged_revision_and_invalidates_on_in_place_mutation` (asserting non-tail `ToolCall`/`Subagent` update bumps `item_revisions[idx]` and re-renders exact updated lines while unchanged items hit cache without hashing).
2. In `crates/mehh-coding-agent/src/session/tests.rs`: `estimate_context_tokens_matches_build_context_messages_estimation`.

- [ ] **Step 2: Run targeted tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib interactive::tests::transcript_cache_hits_on_unchanged; cargo test -p mehh-coding-agent --lib session::tests::estimate_context_tokens_matches`
Expected: FAIL.

- [ ] **Step 3: Implement `item_revisions`, borrowing `estimate_context_tokens`, bounded lock maps & deferred auth scan**

1. Replace `item_hash: [u8; 16]` in `CachedTranscriptEntry` with `item_rev: u64` (keeping `thinking_hash`/`text_hash` ONLY inside the cache-miss branch for `StreamingMarkdownPrefix` incremental reuse!). Maintain `item_revisions: Vec<u64>` in `InteractiveState`, updating via helper methods at all `.items` mutation sites (and reconciling length defensively in `sync_item_revisions` if `push` occurred).
2. Add `SessionManager::estimate_context_tokens(&self, overhead_tokens: usize) -> u64` borrowing `&SessionEntry` along active path without cloning `Message`s, and use it in `render.rs:1364-1370`.
3. Cap `TRUST_LOCKS`, `CONFIG_LOCKS`, `SETTINGS_LOCKS` at `128` entries (`Arc::strong_count == 1` eviction) matching `permissions.rs:11-28`, and bound `state.items` after compaction to match compacted summary + kept messages.
4. In `events/mod.rs:484-543`, when `session.api_key.is_some()` or provider is `faux`, paint frame 0 before running `connected_providers_with_session` in background.

- [ ] **Step 4: Run targeted tests & clippy**

Run: `cargo test -p mehh-coding-agent --lib interactive::tests; cargo test -p mehh-coding-agent --lib session::tests; cargo test -p mehh-coding-agent --test test_tui_headless_e2e; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: All pass.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 5 diff**

---

### Task 6: Tool Hot-Paths (`find`, `grep`) & RAII Atomic Temp-File Cleanup (`core/fs.rs`)

**Files:**
- Modify: `crates/mehh-tools/src/find.rs:169-248`
- Modify: `crates/mehh-tools/src/grep.rs:97-165`
- Modify: `crates/mehh-tools/src/core/fs.rs:224-361`

**Evidence:**
- `find.rs:169-248` collects up to 5,000 `String`s and runs a full sort (`246`) before `results.truncate(limit)` (`248`) (ASCII patterns already use zero-alloc `contains_ascii_ci` at `213-222`; non-ASCII calls `.to_lowercase()`).
- `grep.rs:97-103` collects `lines: Vec<&str>` for the whole file (up to 10 MiB) whenever `context > 0`.
- `core/fs.rs:224-260,319-361` leaves `temp_path`/`hop_path` behind if cancelled mid-`.await`, while lines `236,280` copy potentially read-only permissions onto `temp_path` and line `336` moves the user's only file copy to `hop_path` before `rename(&temp_path, to_req)`.

**Consumers:** `mehh-tools` built-in `find`, `grep`, `write`, `edit`, `apply_patch`, `undo_edit`.

**Interfaces:** Internal to `mehh-tools` (`TempFileCleanupGuard` and `HopRollbackGuard` private RAII guards in `core/fs.rs`).

- [ ] **Step 1: Write failing tests**

1. In `crates/mehh-tools/src/find.rs` tests: `find_bounded_heap_matches_full_sort_and_limit_truncation_order`.
2. In `crates/mehh-tools/src/grep.rs` tests: `grep_context_ring_buffer_merges_overlapping_ranges_and_preserves_truncation`.
3. In `crates/mehh-tools/src/core/fs.rs` tests: `atomic_write_and_case_rename_clean_temp_files_when_future_dropped`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-tools --lib find::tests::find_bounded_heap; cargo test -p mehh-tools --lib core::fs::tests::atomic_write_and_case_rename_clean`
Expected: FAIL.

- [ ] **Step 3: Implement bounded heap in `find.rs`, `VecDeque` ring buffer in `grep.rs`, and dual RAII guards in `core/fs.rs`**

1. In `find.rs`: when pattern has no `/`, fast-accept on `file_name` before formatting `rel_str` (if `file_name` does not match, still fall through to `rel_str` for directory-component matches); maintain a `BinaryHeap<ReverseSortEntry>` of max size `limit` using the exact inverse comparator of `sort_strings_case_insensitive_deterministic` (tracking `total_matched` up to `FIND_MAX_RESULTS` for exact truncation banners).
2. In `grep.rs`: when `context > 0`, scan `text.split_inclusive('\n')` once with a `VecDeque<(usize, &str)>` of capacity `context` + pending post-match countdown, zero whole-file `Vec<&str>` allocation, preserving overlapping range merges & `match_cut_ends`.
3. In `core/fs.rs`: use two distinct RAII guards so cancellation never deletes user data or stalls on read-only files:
   - `TempFileCleanupGuard` for `temp_path`: `Drop` clears the read-only attribute before `std::fs::remove_file` if not disarmed.
   - `HopRollbackGuard { hop_path, restore_to: from_req, state: Inactive | Staged | Committed }` for `atomic_case_rename_with_bytes`: set `Staged` after `rename(from_req, &hop_path)` and `Committed` after `rename(&temp_path, to_req)`; `Drop` synchronously restores `std::fs::rename(&hop_path, &from_req)` when `Staged`, and only removes `hop_path` after `Committed`.

- [ ] **Step 4: Run targeted tests & clippy**

Run: `cargo test -p mehh-tools --lib; cargo clippy --no-deps -p mehh-tools --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: All pass.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 6 diff**

---

### Task 7: Security, Locking & Headless `SIGINT` / RPC Stdin Safety

**Files:**
- Modify: `Cargo.toml:22` (add `"signal"` to `tokio` features — pending Gate #5 approval)
- Modify: `crates/mehh-sandbox/src/backend/windows.rs` (expose safe `pub fn restrict_file_to_current_user(file: &std::fs::File) -> std::io::Result<()>` inside `ALLOWED_UNSAFE_FFI_PREFIX`)
- Modify: `crates/mehh-mcp/src/oauth.rs:615-665`
- Modify: `crates/mehh-coding-agent/src/settings.rs:481-485` & `crates/mehh-coding-agent/src/interactive/commands/settings_ui.rs:5-50,118-123`
- Modify: `crates/mehh-coding-agent/src/trust.rs:254-260`
- Modify: `crates/mehh-cli/src/main.rs:680-759`
- Modify: `crates/mehh-cli/src/lib.rs:405-436`
- Modify: `crates/mehh-coding-agent/src/rpc/mod.rs:1-170`

**Evidence:**
- `crates/mehh-mcp/src/oauth.rs:615-665` creates `mcp-auth.json` parent dir without `0o700` on Unix and omits `restrict_to_current_user_windows_handle` on Windows.
- `settings.rs:481-485` writes `settings.json` unlocked; `trust.rs:254-260` overwrites `trust.json` without re-reading/merging concurrent updates under lock.
- `main.rs:735-742` passes `tokio::io::stdin()` to `rpc::run_rpc_mode` (can stall `Runtime::drop` on early error exit), and headless Print/RPC modes lack `tokio::signal::ctrl_c()` / `SIGTERM` cleanup before `bootstrap::close_mcp`.

**Consumers:**
- `crates/mehh-mcp/src/oauth.rs`, `crates/mehh-coding-agent/src/{settings.rs,trust.rs,rpc/mod.rs}`, `crates/mehh-cli/src/{main.rs,lib.rs}`.

**Interfaces:**
- Produces: `mehh_sandbox::restrict_file_to_current_user(file: &std::fs::File) -> std::io::Result<()>` (safe wrapper in `crates/mehh-sandbox/src/backend/windows.rs`); `settings::with_settings_file_lock` + `pub(crate) fn save_file_unlocked`; `TrustStore::record_decision(path, cwd, level)`; `ChannelAsyncReader` implementing `tokio::io::AsyncRead` in `crates/mehh-cli/src/lib.rs`; `run_with_shutdown_signal(...)` wrapping headless Print & RPC modes.

- [ ] **Step 1: Write failing tests**

1. In `crates/mehh-mcp/src/oauth.rs` tests: `mcp_auth_store_save_enforces_restricted_dir_and_file_permissions` (checking `0o700`/`0o600` on Unix and `restrict_to_current_user_windows_handle` / non-inherited ACL on Windows).
2. In `crates/mehh-coding-agent/src/trust.rs` tests: `trust_store_save_merges_concurrent_project_entries_under_lock`.
3. In `crates/mehh-coding-agent/src/rpc/tests.rs`: `rpc_early_exit_does_not_hang_on_open_stdin`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-mcp --lib oauth::tests::mcp_auth_store_save_enforces; cargo test -p mehh-coding-agent --lib trust::tests::trust_store_save_merges`
Expected: FAIL.

- [ ] **Step 3: Implement `mcp-auth.json` DACL/`0o700`, `settings.json` lock, `trust.json` merge-under-lock, detached RPC stdin reader & `SIGINT`/`SIGTERM` handler**

1. In `crates/mehh-sandbox/src/backend/windows.rs` (inside `ALLOWED_UNSAFE_FFI_PREFIX`, with `// SAFETY:` comments, NOT in `mehh-mcp` which `workspace_guardrails:986-1026` forbids `unsafe` in), expose `pub fn restrict_file_to_current_user(file: &std::fs::File) -> std::io::Result<()>`; call it from `crates/mehh-mcp/src/oauth.rs:615-665` on `tmp_path`'s handle before atomic rename, plus set Unix `0o700` on `parent`.
2. Move `with_settings_file_lock` (with Task 5's 128-entry cap) from `settings_ui.rs:5-50` into `settings.rs`; add `pub(crate) fn save_file_unlocked(path, settings)` called by `settings_ui.rs:123` inside `settings::with_settings_file_lock`, and have `SettingsManager::save_file` acquire `with_settings_file_lock` once and delegate to `save_file_unlocked` (preventing self-deadlock on `/settings`).
3. In `trust.rs`: instead of blindly merging `self.projects` in `save_to` (which resurrects revoked entries), add `TrustStore::record_decision(path, cwd, level)` performing read-modify-write for a single key under `with_trust_file_lock` and call it from `resolve_project_trust_from_reader`.
4. In `Cargo.toml:22` (pending Gate #5 approval), enable `"signal"` feature on `tokio`. In `main.rs:733-759`, wrap headless `CliMode::Text`, `CliMode::Json`, and `CliMode::Rpc` in `tokio::select!` against `ctrl_c()` (+ `SIGTERM` on Unix): on signal, call `boot.session.abort()`, run `bootstrap::close_mcp(boot.mcp_manager.as_ref()).await`, and exit `130`.
5. Replace `tokio::io::stdin()` in `main.rs:738` with a ~25-line zero-dep `ChannelAsyncReader` implementing `tokio::io::AsyncRead` over `spawn_stdin_reader` (`mpsc::Receiver<std::io::Result<Vec<u8>>>`, `buf: Vec<u8>`, `pos: usize`) in `crates/mehh-cli/src/lib.rs` (since `tokio-util` lacks `"io"` feature and `mehh-cli` has neither `tokio-util` nor `futures`) so early RPC errors never block `Runtime::drop`.

- [ ] **Step 4: Run targeted tests & clippy**

Run: `cargo test -p mehh-mcp --lib; cargo test -p mehh-coding-agent --lib trust::tests settings::tests rpc::tests; cargo test -p mehh-cli --lib --bin mehh; cargo clippy --no-deps -p mehh-mcp -p mehh-coding-agent -p mehh-cli -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: All pass.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 7 diff**

---

### Task 8: Approved Cargo Cleanup, CI Workflow Optimization, Untrack Root Dumps & Baseline Re-Measurement

**Files:**
- Modify: `Cargo.toml:41` (remove `tracing`)
- Modify: `crates/mehh-mcp/Cargo.toml:19` (remove `tracing`)
- Modify: `crates/mehh-mcp/src/{client.rs:243,359,531,oauth.rs:702,759,1622,transport.rs:659,681,2190}` (remove the 9 no-op `tracing::warn!` macros or route via optional non-stderr callback on `McpManager`; NEVER use `eprintln!` outside `mehh-cli` per `workspace_guardrails:1028-1069`)
- Modify: `crates/mehh-agent/Cargo.toml:9` (move `tokio` to `[dev-dependencies]`)
- Modify: `.github/workflows/ci.yml` & `.github/workflows/macos.yml` (skip redundant `cargo check` before `cargo clippy --all-targets`, add `paths-ignore` for `landing/**`, `*.md`, `*_dump*.txt`, `*_dump_parts/**`; apply `main`/tag `if:` condition to **both** `Build Windows release binary` and `Upload mehh.exe artifact`)
- Modify: `.gitignore:64-69` (add `provider_dump_parts/` and `sandbox_dump_parts/`) & git index `git rm --cached` on all 5 tracked dump dirs (`mehhcode_dump_parts/`, `provider_dump_parts/`, `sandbox_dump_parts/`, `tools_dump_parts/`, `tui_dump_parts/`) + 4 root `.txt` dumps (`execpolicy_dump.txt`, `mehhcode_source_dump.txt`, `modified_diff_dump.txt`, `modified_files_dump.txt`), preserving `.agents/skills/review-export/scripts/export_review_dumps.py`.

**Evidence:**
- `Cargo.toml:41` + `crates/mehh-mcp/Cargo.toml:19` declare `tracing` with zero `tracing_subscriber` anywhere and only 9 `tracing::warn!` calls (`mehh-mcp`).
- `crates/mehh-agent/Cargo.toml:9` lists `tokio` in `[dependencies]` when production code only uses `tokio_util::sync::CancellationToken` and `futures` (100% of `tokio::` calls are in `#[cfg(test)]`).
- `.github/workflows/ci.yml:41-55` and `macos.yml:37-41` run `cargo check --all-targets` immediately before `cargo clippy --all-targets`, and trigger full Rust CI on `landing/`-only changes.
- ~22.7 MB of review dumps are tracked in git despite `.gitignore:64-69`.

- [ ] **Step 1: Verify `mehh-agent` prod code compiles without `tokio` in `[dependencies]` and remove `tracing`**

Move `tokio = { workspace = true }` in `crates/mehh-agent/Cargo.toml` into `[dev-dependencies]`; remove `tracing` from `Cargo.toml` and `crates/mehh-mcp/Cargo.toml`; remove the 9 dead `tracing::warn!` calls in `mehh-mcp` (preserving inline comments/error returns, or routing through a non-stderr warning hook — zero `eprintln!` in `mehh-mcp`).

- [ ] **Step 2: Optimize `.github/workflows/{ci.yml,macos.yml}`, complete `.gitignore` & untrack tracked dump files**

Add `paths-ignore`, remove duplicate `cargo check` step before `cargo clippy --all-targets`, apply `if: matrix.os == 'windows-latest' && (github.ref == 'refs/heads/main' || startsWith(github.ref, 'refs/tags/'))` to **both** `Build Windows release binary` (`ci.yml:59-62`) and `Upload mehh.exe artifact` (`ci.yml:64-72`), add `provider_dump_parts/` and `sandbox_dump_parts/` to `.gitignore`, and run `git rm --cached -r` on the 5 dump dirs + 4 root dump `.txt` files (preserving `.agents/skills/review-export/`).

- [ ] **Step 3: Full Guardrail & Contract Verification + After Benchmark**

Run:
1. `cargo test -p mehh-cli --test workspace_guardrails --test anti_drift_guardrails --test wiring_contracts`
2. `cargo clippy --no-deps -p mehh-agent -p mehh-mcp -p mehh-cli -- -D warnings -D clippy::unwrap_used -D clippy::panic`
3. Rebuild `cargo build -p mehh-cli --bin mehh` and re-run the exact baseline probe script from Phase 2:
   - Verify all 4 SHA-256 fingerprints (`--version`, `--list-models`, faux minimal, `--mode rpc get_state`) match baseline 100% (`Gate #3` zero drift).
   - Verify `faux_default_tools_with_session` drops from `220.29 ms` toward `~30-40 ms` and `cargo check`/`mehh.exe` size improves.

- [ ] **Step 4: Run final `/requesting-code-review` across whole Track A branch**
