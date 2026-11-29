# Project 1 Phase 1a: True Append-Only Prompt Cache & Telemetry Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Preserve conversation prefix KV caches byte-for-byte across BOTH mid-loop tool turns and multi-turn user prompts (Option A), wire host-gated OpenAI `prompt_cache_key` and `prompt_cache_retention: "24h"` across Chat Completions and Responses APIs, replace `PI_CACHE_RETENTION` with `MEHH_CACHE_RETENTION` + `/settings` UI, and add cache hit telemetry to `/session`.

**Architecture:** Expose zero-new-dep SHA-256 helpers in `mehh-ai`, share one host/compat-gated OpenAI cache parameter helper across `openai.rs` and `openai_responses.rs` (supporting `openai`, `openai-responses`, `openai-codex`, and `openai-chatgpt` on `api.openai.com`), pre-attach changed `<working_checklist>` blocks onto `user_msg` at prompt preparation while forbidding retroactive mutation of `messages[0..len-1]` in `prepare_request`, expose `cache_retention` in `Settings` and `/settings` (at row index 7), and aggregate cumulative cache hit rates over `active_path_entries()` in `/session`.

**Tech Stack:** Rust (Edition 2021), `sha2`, `serde`, `serde_json`, `mehh-ai`, `mehh-coding-agent`, `mehh-cli`.

**Spec:** `docs/superpowers/specs/2026-11-28-cache-patch-undo-design.md`

## Global Constraints

- Preserve the 5-layer crate dependency graph enforced by `crates/mehh-cli/tests/workspace_guardrails.rs`; zero edits to `Cargo.toml` or `Cargo.lock`.
- All created and modified files must be UTF-8 without BOM and pass `-D clippy::unwrap_used -D clippy::panic` on `--lib --bins` plus `-D warnings` with `--no-deps`.
- PowerShell 5.1 shell: chain commands with `;`, never `&&`.
- Run targeted Cargo checks only (`cargo test -p ...`, `cargo clippy -p ... --no-deps`); never run `cargo build --release` locally.
- Put `MEHH_CACHE_RETENTION` process-env tests in a dedicated integration binary (`crates/mehh-ai/tests/test_cache_retention_env.rs`) so parallel unit tests never race on process env vars.
- Append `"cache_retention"` at the end of `build_settings_list` (index 7, after `follow_up_mode`) so existing row-index tests (`interactive/tests.rs:3143-3149`) remain intact.
- Never commit unless the user explicitly asks.

## Review Focus

1. **Multi-turn user prompt prefix immutability (`Turn 1 -> Turn 2 -> Turn 3`):** When Turn 1 has active `todo` or `.mehh/MOIM.md`, `SessionManager` must persist the exact `User` message sent on Turn 1, and Turn 2 (`session.prompt("next")`) must leave `messages[0..len-1]` byte-for-byte identical on the wire while appending only changed `<working_checklist>` state to the new tail `User` message (pinned in Task 3 `multi_turn_prompts_preserve_exact_wire_prefix_across_todo_and_moim_updates`).
2. **Both `openai.rs` (Chat Completions) and `openai_responses.rs` (Responses) + Azure/proxy exclusion:** `openai/gpt-5`, `openai/gpt-4.1`, `openai/codex`, and `openai-codex` on `api.openai.com` must emit `prompt_cache_key` and `prompt_cache_retention: "24h"` when `CacheRetention::Long`, while `"azure-openai-responses"`, `"groq"`, `"openrouter"`, and custom `http://localhost:11434/v1` base URLs emit neither unless `compat.supports_prompt_cache_key == Some(true)` (pinned in Task 1 `openai_chat_and_responses_gate_cache_params_by_host_provider_and_model`).
3. **Oversized or UTF-8 `session_id` (`> 64` bytes):** Must hash deterministically into `mehh:<hex59>` (`64` ASCII graphic bytes) without slicing mid-codepoint (pinned in Task 1 `derive_prompt_cache_key_bounds_long_and_unicode_ids`).
4. **Mid-loop `todo` mutation, same-length `.mehh/MOIM.md` edit/delete, and Case B mid-turn compaction:** When `messages.last()` is `ToolResult`, `prepare_request` must never touch earlier messages, must bypass `MOIM_CACHE` so same-length/same-tick edits (`"Goal A"` -> `"Goal B"`) append at the tail `ToolResult` and deletion resets the hash, and must re-attach active tasks once after mid-turn overflow compaction (pinned in Task 3).
5. **`/session` zero-token `NaN` guard, `cache_write` denominator, and `/settings` row stability:** `/session` must report `0.0% hit` on empty sessions and preserve pre-compaction cache totals via `active_path_entries()`; `/settings` must cycle/set `cache_retention` without shifting row 5 (`steering_mode`) (pinned in Task 4).

---

### Task 1: `mehh-ai` SHA-256 Helpers, `MEHH_CACHE_RETENTION`, Catalog Flags, and Dual-API OpenAI Cache Wiring

**Files:**
- Modify: `crates/mehh-ai/src/lib.rs:47-60`
- Modify: `crates/mehh-ai/src/types.rs:383-450`
- Modify: `crates/mehh-ai/src/catalog.rs:116-251`
- Modify: `crates/mehh-ai/src/openai.rs:74-84,522-614`
- Modify: `crates/mehh-ai/src/openai_responses.rs:57-66,484-546`
- Create: `crates/mehh-ai/tests/test_cache_retention_env.rs`

**Evidence:**
- `crates/mehh-ai/Cargo.toml` already declares `sha2 = { workspace = true }`.
- `crates/mehh-ai/src/types.rs:446-449` currently reads `std::env::var("PI_CACHE_RETENTION")`.
- `crates/mehh-ai/src/catalog.rs:117-230` defines `openai/gpt-4.1`, `openai/gpt-4.1-mini`, `openai/gpt-5`, and `openai/codex` with `api: "openai-completions"` (`openai.rs`), while line 232 defines `openai-responses/gpt-4.1` (`openai_responses.rs`), all with `compat: None`.
- `crates/mehh-ai/src/http_safety.rs:75` provides `pub fn normalized_url_host(url: &reqwest::Url) -> Option<String>`.
- `crates/mehh-ai/src/openai.rs:332`, `openai_responses.rs:280`, and `crates/mehh-coding-agent/src/auth.rs:27` recognize `"openai-codex"` / `"openai-chatgpt"` alongside `"openai"` and `"openai-responses"`.

**Interfaces:**
- Consumes: `sha2::{Digest, Sha256}`, `crate::http_safety::normalized_url_host`, `StreamOptions::{session_id, cache_retention}`.
- Produces:
  - `pub fn sha256_bytes(data: &[u8]) -> [u8; 32]` and `pub fn sha256_hex(data: &[u8]) -> String` in `mehh_ai`.
  - `ModelCompat::supports_prompt_cache_key: Option<bool>` and `pub fn derive_prompt_cache_key(session_id: &str) -> String` in `mehh_ai::types`.
  - `pub(crate) fn apply_openai_cache_params(req_map: &mut serde_json::Map<String, serde_json::Value>, model: &Model, options: &StreamOptions, default_base: &str)` in `mehh_ai::openai` (called by both `build_openai_request` and `build_openai_responses_request`).

- [ ] **Step 1: Write failing tests in `crates/mehh-ai/tests/test_cache_retention_env.rs`, `types.rs`, `openai.rs`, and `openai_responses.rs`**

Add tests:
- `test_cache_retention_env.rs`: `resolve_cache_retention_reads_mehh_env_and_ignores_pi_env` verifying `MEHH_CACHE_RETENTION=long` -> `CacheRetention::Long`, `MEHH_CACHE_RETENTION=none` -> `CacheRetention::None`, and `PI_CACHE_RETENTION=none` (with `MEHH_CACHE_RETENTION` unset) -> `CacheRetention::Short`.
- `types.rs`: `derive_prompt_cache_key_bounds_long_and_unicode_ids` asserting `""` / `"   "` -> `""`, `"sess-123"` -> `"sess-123"`, 80-byte ASCII and `"phiên-việt-1"` -> `"mehh:"` + 59 lowercase hex chars (`len() == 64`, `bytes().all(|b| b.is_ascii_graphic())`).
- `openai.rs` & `openai_responses.rs`: `openai_chat_and_responses_gate_cache_params_by_host_provider_and_model` asserting:
  1. Builtin `openai/gpt-5`, `openai/gpt-4.1`, `openai/codex` (`build_openai_request`) and `openai-responses/gpt-4.1` (`build_openai_responses_request`) with `session_id: Some("s1")`, `cache_retention: Some(CacheRetention::Long)` emit `"prompt_cache_key": "s1"` AND `"prompt_cache_retention": "24h"`.
  2. Custom discovered `Model { id: "gpt-5.1-codex", provider: "openai-codex", base_url: "", compat: None, .. }` emits both `"prompt_cache_key"` and `"prompt_cache_retention": "24h"`, whereas `openai/gpt-4o` (`supports_long_cache_retention` unset, non-4.1/5/codex ID) emits `"prompt_cache_key"` only (omits `"prompt_cache_retention"`).
  3. `CacheRetention::None` omits both fields.
  4. `provider: "azure-openai-responses"`, `provider: "groq"`, `provider: "openrouter"`, and `Model { provider: "openai", base_url: "http://localhost:11434/v1", .. }` omit both fields unless `compat.supports_prompt_cache_key == Some(true)`.

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p mehh-ai derive_prompt_cache_key; cargo test -p mehh-ai openai_chat_and_responses_gate_cache_params; cargo test -p mehh-ai --test test_cache_retention_env`
Expected: FAIL to compile (`derive_prompt_cache_key` and `supports_prompt_cache_key` undefined).

- [ ] **Step 3: Implement SHA-256 helpers, catalog compat flags, and `apply_openai_cache_params`**

- In `crates/mehh-ai/src/lib.rs`: implement `sha256_bytes` and `sha256_hex` (formatting 32 bytes as 64 lowercase hex chars).
- In `crates/mehh-ai/src/types.rs`: add `#[serde(default, skip_serializing_if = "Option::is_none")] pub supports_prompt_cache_key: Option<bool>` to `ModelCompat`; switch `resolve_cache_retention` to `MEHH_CACHE_RETENTION`; implement `derive_prompt_cache_key`.
- In `crates/mehh-ai/src/catalog.rs`: set `compat: Some(ModelCompat { supports_long_cache_retention: Some(true), ..Default::default() })` on `openai/gpt-4.1`, `openai/gpt-4.1-mini`, `openai/gpt-5`, `openai/codex`, and `openai-responses/gpt-4.1`.
- In `crates/mehh-ai/src/openai.rs` (and called from `openai_responses.rs`): implement `apply_openai_cache_params`:
  ```rust
  fn is_openai_24h_cache_model(model_id: &str) -> bool {
      let id = model_id.trim().to_ascii_lowercase();
      let bare = id.rsplit('/').next().unwrap_or(&id);
      bare == "gpt-4.1"
          || bare.starts_with("gpt-4.1-")
          || bare == "gpt-5"
          || bare.starts_with("gpt-5-")
          || bare.starts_with("gpt-5.")
          || bare == "codex"
          || bare.starts_with("codex-")
  }
  ```
  Resolve effective URL (`if model.base_url.trim().is_empty() { default_base } else { model.base_url.trim() }`), parse via `reqwest::Url::parse`, extract host via `crate::http_safety::normalized_url_host`, gate `prompt_cache_key` on `compat.supports_prompt_cache_key.unwrap_or(is_official_openai_provider && host == Some("api.openai.com"))`, and gate `"prompt_cache_retention": "24h"` on `retention == CacheRetention::Long` and `compat.supports_long_cache_retention.unwrap_or(host == Some("api.openai.com") && is_openai_24h_cache_model(&model.id))`.

- [ ] **Step 4: Run tests and Clippy to verify GREEN**

Run: `cargo test -p mehh-ai; cargo test -p mehh-ai --test test_cache_retention_env; cargo clippy -p mehh-ai --no-deps --all-targets -- -D warnings`
Expected: PASS with 0 warnings.

---

### Task 2: `Settings::cache_retention`, `/settings` UI Integration, and Session/Subagent Stream Options

**Files:**
- Modify: `crates/mehh-coding-agent/src/settings.rs:274-410,525-586`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/settings_ui.rs:7-20,515-535,700-838`
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:124-165`
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:402-417`
- Modify: `crates/mehh-coding-agent/src/agent_session/tools.rs:257-272`
- Modify: `crates/mehh-coding-agent/src/subagent/mod.rs:54-175`
- Modify: `crates/mehh-coding-agent/src/subagent/runner.rs:420-460`
- Test: `crates/mehh-coding-agent/src/settings.rs`, `crates/mehh-coding-agent/src/interactive/tests.rs`, `crates/mehh-coding-agent/src/agent_session/tests.rs`, `crates/mehh-coding-agent/src/subagent/tests.rs`

**Evidence:**
- All `Settings { ... }` struct literals across `crates/` already end with `..Default::default()` / `..Settings::default()` EXCEPT the 3 test literals at `crates/mehh-coding-agent/src/settings.rs:525,553,570`.
- `crates/mehh-coding-agent/src/interactive/tests.rs:3143-3149` presses `"down"` 5 times in `/settings` and asserts `selected_id == Some("steering_mode")` (index 5); appending `"cache_retention"` after `"follow_up_mode"` (index 7) preserves all existing indices `0..=6`.
- `crates/mehh-coding-agent/src/subagent/runner.rs:434-490` holds child ID in `child_agent_id`; `AgentSession::reload()` refreshes `SubagentTool` via `build_subagent_tool` (`agent_session/tools.rs:258`).

**Interfaces:**
- Consumes: `mehh_ai::CacheRetention`, `StreamOptions::{session_id, cache_retention}`.
- Produces:
  - `Settings::cache_retention: Option<mehh_ai::CacheRetention>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`).
  - `/settings` item `"cache_retention"` (`"short"` / `"long"` / `"none"`, aliases `"cache_retention" | "cache"`).
  - `SubagentTool::cache_retention: Option<mehh_ai::CacheRetention>` + `pub fn with_cache_retention(mut self, cache_retention: Option<mehh_ai::CacheRetention>) -> Self`.

- [ ] **Step 1: Write failing tests**

- `settings.rs`: `settings_merges_and_roundtrips_cache_retention` testing JSON `"cacheRetention": "long"` roundtrip and `SettingsManager::merge`.
- `interactive/tests.rs`: `settings_command_cycles_and_sets_cache_retention_without_shifting_existing_rows` verifying `/settings cache_retention long`, cycling `short -> long -> none`, `copy_toggle` persistence, and row 5 remaining `"steering_mode"`.
- `agent_session/tests.rs`: `prepare_prompt_sets_session_id_and_cache_retention_on_stream_options`.
- `subagent/tests.rs`: `subagent_child_receives_child_session_id_and_cache_retention` verifying `FauxProvider` captures child `mehh-agent-...` `session_id` and `CacheRetention::Long`.

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p mehh-coding-agent cache_retention`
Expected: FAIL to compile (`no field cache_retention on type Settings`).

- [ ] **Step 3: Implement `Settings::cache_retention`, `/settings` row & handlers, and session/subagent wiring**

- Update `Settings` + `SettingsManager::merge` + the 3 test literals in `crates/mehh-coding-agent/src/settings.rs`.
- In `crates/mehh-coding-agent/src/interactive/commands/settings_ui.rs`: add `"cache_retention"` to `copy_toggle`, append `SettingItem::new("cache_retention", "Prompt cache", ...)` with category `"PERFORMANCE"` at index 7 of `build_settings_list`, and wire `"cache_retention"` in `apply_setting_cycle_dir`, `canonical_setting_key` (`"cache_retention" | "cache"`), and `apply_setting_value`.
- In `prompt.rs` (`prepare_prompt_content`), set `config.stream_options.session_id = Some(self.session.session_id().to_string())` and `config.stream_options.cache_retention = self.settings.cache_retention`.
- In `subagent/mod.rs`, `subagent/runner.rs`, `agent_session/mod.rs`, and `agent_session/tools.rs`, wire `SubagentTool::cache_retention` + `child_agent_id`.

- [ ] **Step 4: Run tests to verify GREEN**

Run: `cargo test -p mehh-coding-agent settings::tests; cargo test -p mehh-coding-agent cache_retention; cargo test -p mehh-coding-agent settings_60x20_lower_rows`
Expected: PASS.

---

### Task 3: True Append-Only `<working_checklist>` / MOIM Across Tool Loops AND Multi-Turn Prompts

**Files:**
- Modify: `crates/mehh-coding-agent/src/todo.rs:110-178,233-475`
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:80-112,206-340`
- Modify: `crates/mehh-coding-agent/src/agent_session/tests.rs:1063-1117`
- Test: `crates/mehh-coding-agent/src/agent_session/tests.rs` & `crates/mehh-coding-agent/tests/test_todo_moim.rs`

**Evidence:**
- `crates/mehh-agent/src/agent_loop.rs:146-160,284,525`: `run_agent_loop` pushes `prompts` (`user_msg`) to `new_messages` before `prepare_request` runs; `finish_prompt` (`prompt.rs:401-407`) persists `new_messages` to `SessionManager`. Pre-attaching changed `<working_checklist>` onto `user_msg` in `prepare_prompt_content` ensures `SessionManager` persists the exact wire bytes.
- `crates/mehh-coding-agent/src/agent_session/tests.rs:535` calls `hook(ctx).await.expect("update")` 3 times on `[user]`, so `prepare_request` must still return `Some(update)` when the tail `Message::User` already carries `<working_checklist>` (via idempotent `replace_moim_text` on the tail `User` only).
- `crates/mehh-coding-agent/src/agent_session/tests.rs:1063-1117` (`prepare_request_deduplicates_moim_blocks_across_messages`) previously forced stripping `messages[0]`; per Option A, update it to assert `messages[0]` stays untouched while `messages[1]` collapses duplicate blocks to 1.

**Interfaces:**
- Consumes: `mehh_ai::sha256_bytes` (Task 1), `TodoState`.
- Produces:
  - `pub const CLEARED_CHECKLIST_BLOCK: &str = "<working_checklist>\nAll working tasks cleared.\n</working_checklist>";` in `mehh_coding_agent::todo`.
  - `TodoState::format_tasks_block(&self) -> Option<String>` and `TodoState::format_moim_file_block(&self, cwd: &Path, trusted: bool) -> Option<(String, [u8; 32])>` (bypassing `MOIM_CACHE`).
  - True append-only `prepare_prompt_content` + `prepare_request` in `prompt.rs`.

- [ ] **Step 1: Write failing tests (and update `prepare_request_deduplicates_moim_blocks_across_messages` for Option A)**

- In `crates/mehh-coding-agent/tests/test_todo_moim.rs`: `test_todo_tool_mutations_append_working_checklist_to_tool_result` verifying `add`, `update`, and `replace` include `<working_checklist>` in `ToolResult`, and `clear` includes `CLEARED_CHECKLIST_BLOCK`.
- In `crates/mehh-coding-agent/src/agent_session/tests.rs`:
  - Update `prepare_request_deduplicates_moim_blocks_across_messages` (`1063-1117`): assert `out_msgs[0]` is byte-identical to `stale_msg` (historical prefix untouched) and `out_msgs[1]` collapses `dup1`+`dup2` into 1 `<working_checklist>` containing `"active task"`.
  - Add `multi_turn_prompts_preserve_exact_wire_prefix_across_todo_and_moim_updates`: runs 3 full `session.prompt(...)` turns against `FauxProvider` (Turn 1 starts with `.mehh/MOIM.md` + `todo` item and executes a `todo` update tool call; Turn 2 sends a follow-up user prompt with unchanged checklist; Turn 3 sends a third user prompt after adding another task) and inspects `provider.recorded_requests()` to prove every earlier wire message (`req_n.messages[0..prev_len]`) is **100% byte-identical** to `req_{n-1}.messages[0..prev_len]`.
  - Add `prepare_request_appends_moim_file_delta_at_tail_when_disk_changes`: verifies same-length edit (`"Goal A"` -> `"Goal B"`) on `.mehh/MOIM.md` mid-loop appends only to the tail `ToolResult` without touching `messages[0]`, and deleting `.mehh/MOIM.md` resets `last_moim_file_hash` so recreating `"Goal A"` triggers delivery again.
  - Add `prepare_request_reattaches_checklist_after_mid_turn_compaction`: simulates Case B continuation (`[System("summary"), Assistant(tool_call), ToolResult(read)]` with active `todo_state`) and asserts `format_tasks_block()` is appended once to the tail `ToolResult`.

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p mehh-coding-agent --test test_todo_moim; cargo test -p mehh-coding-agent multi_turn_prompts_preserve_exact_wire_prefix`
Expected: FAIL (`TodoTool` lacks `<working_checklist>`, Turn 2 mutates `messages[0]`).

- [ ] **Step 3: Implement true append-only `<working_checklist>` / MOIM in `todo.rs` and `prompt.rs`**

- In `crates/mehh-coding-agent/src/todo.rs`:
  - Extract `read_bounded_moim_uncached(cwd: &Path) -> Option<String>` (reused by `read_bounded_moim`), add `CLEARED_CHECKLIST_BLOCK`, `format_tasks_block(&self) -> Option<String>`, and `format_moim_file_block(&self, cwd: &Path, trusted: bool) -> Option<(String, [u8; 32])>`.
  - Update `TodoTool::description()` and append `format_tasks_block()` on `add`/`update`/`replace` and `CLEARED_CHECKLIST_BLOCK` on `clear`.
- In `crates/mehh-coding-agent/src/agent_session/prompt.rs`:
  - Implement `last_working_checklist_in_messages(messages: &[Message]) -> Option<&str>` scanning `messages` in reverse (`User` and `ToolResult` text) for the last `<working_checklist>...</working_checklist>` slice.
  - In `prepare_prompt_content`: when `expanded_content` is non-empty, compute `current_block = self.todo_state.try_read().ok().and_then(|g| g.format_moim_block(&self.cwd, self.trusted))`. If `Some(ref b)` and `last_working_checklist_in_messages(&history) != Some(b.as_str())`, append `\n\n{b}` to `user_msg`; if `None` and `last_working_checklist_in_messages(&history).is_some_and(|prev| prev != CLEARED_CHECKLIST_BLOCK)`, append `\n\n{CLEARED_CHECKLIST_BLOCK}` to `user_msg`.
  - In `prepare_request`: track `last_moim_file_hash: Arc<Mutex<Option<[u8; 32]>>>` and `checked_post_compaction: Arc<AtomicBool>`. Branch on `ctx.messages.last()`:
    1. `Some(Message::ToolResult(_))`: never touch `ctx.messages[..len-1]`; append changed `MOIM.md` block (or reset hash to `None` when absent) and Case B post-compaction `format_tasks_block()` onto the tail `ToolResult` only.
    2. `Some(Message::User(_))`: sync `*last_moim_file_hash`; never touch `ctx.messages[..len-1]`; update ONLY the tail `Message::User` via `replace_moim_text` when `block_opt` (or `CLEARED_CHECKLIST_BLOCK` after external clear) differs from `last_working_checklist_in_messages(&ctx.messages[..len-1])` OR when the tail `User` itself already contains `<working_checklist>`.
    3. Otherwise (no tail `ToolResult` and no `Message::User` anywhere in `ctx.messages`): insert fallback `User` after leading `System` messages when `block_opt` is `Some`.

- [ ] **Step 4: Run MOIM & session tests to verify GREEN**

Run: `cargo test -p mehh-coding-agent --test test_todo_moim; cargo test -p mehh-coding-agent moim; cargo test -p mehh-coding-agent prepare_request_; cargo test -p mehh-coding-agent multi_turn_prompts_preserve_exact_wire_prefix`
Expected: PASS across all MOIM and multi-turn prefix tests.

---

### Task 4: `/session` Cache Hit Telemetry & Full Phase 1a Verification

**Files:**
- Modify: `crates/mehh-coding-agent/src/interactive/commands/mod.rs:1135-1153`
- Test: `crates/mehh-coding-agent/src/interactive/tests.rs`

**Evidence:**
- `crates/mehh-coding-agent/src/session/projection.rs:209` provides `active_path_entries(&self) -> Vec<&SessionEntry>`.
- `crates/mehh-coding-agent/src/session/types.rs:293-315` defines `SessionEntryKind::Message` and `SessionEntryKind::Usage { usage, .. }` (which never duplicates `Message::Assistant` usage; verified via `git grep append_usage`).

**Interfaces:**
- Consumes: `SessionManager::active_path_entries()`, `SessionEntryKind::{Message, Usage}`, `mehh_ai::Usage`.
- Produces: Cumulative token & cache hit line `Cache: {cache_read} read, {cache_write} write ({hit_pct:.1}% hit)` in `/session`.

- [ ] **Step 1: Write failing test in `crates/mehh-coding-agent/src/interactive/tests.rs`**

Add `session_command_reports_cache_hit_percentage_and_handles_zero_tokens`:
- Asserts empty session `/session` outputs `Cache: 0 read, 0 write (0.0% hit)` (no `NaN`).
- Appends two `Message::Assistant` entries `(input: 200, cache_read: 600, cache_write: 100)` and `(input: 200, cache_read: 1000, cache_write: 0)`, runs `/session`, and asserts `Cache: 1600 read, 100 write (76.2% hit)`.
- Appends a `SessionEntryKind::Compaction` entry and runs `/session` again, asserting `1600 read, 100 write (76.2% hit)` survives compaction.

- [ ] **Step 2: Run test to verify RED**

Run: `cargo test -p mehh-coding-agent session_command_reports_cache_hit_percentage`
Expected: FAIL (`Cache:` missing from `/session` output).

- [ ] **Step 3: Implement `/session` cache telemetry**

In `crates/mehh-coding-agent/src/interactive/commands/mod.rs` (`"/session"` arm), iterate `s.active_path_entries()` summing `input`, `output`, `cache_read`, and `cache_write` across `SessionEntryKind::Message { message: Message::Assistant(a) }` and `SessionEntryKind::Usage { usage, .. }`. Compute `total_input = input.saturating_add(cache_read).saturating_add(cache_write)` and `hit_pct = if total_input == 0 { 0.0 } else { (cache_read as f64 / total_input as f64) * 100.0 }`, appending `Tokens: {total_input} in / {output} out\nCache: {cache_read} read, {cache_write} write ({hit_pct:.1}% hit)`.

- [ ] **Step 4: Run full Phase 1a verification suite**

Run:
`cargo test -p mehh-ai`
`cargo test -p mehh-ai --test test_cache_retention_env`
`cargo test -p mehh-coding-agent --test test_todo_moim`
`cargo test -p mehh-coding-agent settings::tests`
`cargo test -p mehh-coding-agent cache_retention`
`cargo test -p mehh-coding-agent prepare_request_`
`cargo test -p mehh-coding-agent multi_turn_prompts_preserve_exact_wire_prefix`
`cargo test -p mehh-coding-agent session_command_reports_cache_hit_percentage`
`cargo clippy -p mehh-ai --no-deps --all-targets -- -D warnings`
`cargo clippy -p mehh-coding-agent --no-deps --lib --bins -- -D clippy::unwrap_used -D clippy::panic -D warnings`
`cargo test -p mehh-cli --test workspace_guardrails`
Expected: All PASS with zero warnings or unwrap/panic violations.
