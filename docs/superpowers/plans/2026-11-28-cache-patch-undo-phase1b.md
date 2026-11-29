# Project 1 Phase 1b: Atomic `apply_patch`, Multi-Path Security, and Transactional Undo Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add grammar-prompted, multi-file `apply_patch` with minimal-span context preservation, writes-before-deletes 2-phase commit/rollback, Windows 2-hop case-only rename safety, and BOM/CRLF preservation; enforce fail-closed multi-path security/TOCTTOU binding across all invocation paths (`apply_patch`, `undo_edit` `last_tx`, `codemode`); upgrade `EditUndoStore` to SHA-256-guarded transactions isolated across session switches; and add TUI `/undo`.

**Architecture:** Extract shared BOM/CRLF replacement, Windows 2-hop case-rename, and sorted multi-key mutation queue helpers inside `mehh-tools`, build `crates/mehh-tools/src/apply_patch/` (`parser`, `matcher`, `tool`) using `ChunkLineOp` minimal diff-span extraction so untouched context lines are never overwritten, propagate `__mehh_inspected_targets` across `mehh-agent`, `mehh-codemode`, and `mehh-mcp`, share an `UndoStoreSlot` across `ToolInspectionManager` / `SecurityInspector` / `PermissionInspector` (preserved across `reload_policy`), and back `undo_edit` + `/undo` with a shared `Arc<EditUndoStore>` cleared at all 5 session-switch boundaries.

**Tech Stack:** Rust (Edition 2021), Tokio, `similar 2`, `globset`, `serde_json`, `mehh_ai::sha256_bytes`, `mehh-tools`, `mehh-agent`, `mehh-codemode`, `mehh-mcp`, `mehh-coding-agent`, `mehh-cli`.

**Spec:** `docs/superpowers/specs/2026-11-28-cache-patch-undo-design.md`

## Global Constraints

- Implement Phase 1a before Phase 1b (`mehh_ai::sha256_bytes` from Phase 1a Task 1 is consumed here so `Cargo.toml` and `Cargo.lock` require zero changes).
- Preserve the 5-layer crate dependency graph enforced by `crates/mehh-cli/tests/workspace_guardrails.rs`.
- All created and modified files must be UTF-8 without BOM and pass `-D clippy::unwrap_used -D clippy::panic` on `--lib --bins` plus `-D warnings` with `--no-deps`.
- PowerShell 5.1 shell: chain commands with `;`, never `&&`.
- Run targeted Cargo checks only (`cargo test -p ...`, `cargo clippy -p ... --no-deps`); never run `cargo build --release` locally.
- Keep `FEATURE_MAP.md` ownership entries synced using separate backticked file paths (never `{a,b}` brace expansion) and update built-in slash command count (`30 -> 31`).
- Never commit unless the user explicitly asks.

## Review Focus

1. **Minimal-span `matcher.rs` on overlapping context & fuzzy-matched context lines + Claude/Gemini `@@ -l,s +l,s @@` headers:** Two `@@` chunks 3 lines apart sharing context lines AND fuzzy Tier 3/4 matches on tab-indented/Unicode-quoted context lines must apply cleanly while leaving untouched context bytes 100% intact (pinned in Task 2 `matcher_preserves_untouched_context_bytes_and_handles_overlapping_chunk_context`).
2. **Windows NTFS directory-entry casing on case-only rename (`foo.rs` -> `Foo.rs`) & writes-before-deletes Phase 2 rollback:** `std::fs::read_dir` must observe exact `"Foo.rs"` casing on Windows (and `"foo.rs"` after `last_tx` undo), and when Hunk #1 is `Delete File a.rs` + Hunk #2 `Update File b.rs` fails in Phase 2, `a.rs` must never be deleted (pinned in Task 5 `apply_patch_case_only_rename_changes_real_dir_entry_case_and_undoes` and `apply_patch_phase2_writes_before_deletes_and_rolls_back_on_commit_error`).
3. **Multi-file security & permission combiners + `/reload` survival (`apply_patch` & `undo_edit` `last_tx`):** Out-of-cwd + `.env` -> `Deny`; partial `AlwaysAllow` -> `None` (prompts); workspace `NeverAllow` on Hunk #2 or `last_tx` -> `Deny`; `reload_policy` preserves `UndoStoreSlot` (pinned in Task 5).
4. **QuickJS `codemode` forged `__mehh_inspected_targets` stripping & late-pushed `last_tx` TOCTTOU block:** Forged `__mehh_inspected_targets` from JS or LLM args is stripped, and `undo_last_transaction` rejects any transaction whose targets are missing or mismatched from `Some(&approved_map)` (pinned in Task 3 and Task 4).
5. **Session-switch `EditUndoStore::clear()` & busy/Chat `/undo` guards:** `/new`, `/import`, `SelectorKind::Resume`, `RpcCommand::NewSession`, and `RpcCommand::SwitchSession` must clear `undo_store` so Session B cannot undo Session A's edits; `/undo` must refuse when `state.is_busy` or in `PermissionMode::Chat` (pinned in Task 6).

---

### Task 1: Shared Text/CRLF Helpers, Windows 2-Hop Case Rename, and Multi-Key Mutation Queue

**Files:**
- Create: `crates/mehh-tools/src/core/text.rs`
- Modify: `crates/mehh-tools/src/core/mod.rs`
- Modify: `crates/mehh-tools/src/core/fs.rs:112-183`
- Modify: `crates/mehh-tools/src/edit.rs:49-181,271-442,665-672,918-948`
- Modify: `crates/mehh-tools/src/file_mutation_queue.rs:39-80`

**Evidence:**
- `crates/mehh-tools/src/edit.rs:71,668,921,943` are the only 4 occurrences of `apply_replacements_to_original` across `crates/`.
- `crates/mehh-tools/src/core/fs.rs:162` (`tokio::fs::rename(&temp_path, path)`) preserves old filename casing on Windows NTFS when `path` already exists; hopping `from_resolved` to `.mehh-case-hop-<pid>-<uuid>` before renaming `temp_path -> to_resolved` forces NTFS to allocate the new casing.

**Interfaces:**
- Consumes: `get_mutation_queue_key`, `resolve_write_target`, `targets_match`, `write_temp_exclusive`.
- Produces:
  - `pub(crate) struct MatchedReplacement { pub start: usize, pub end: usize, pub new_text: String }` in `core::text`.
  - `pub(crate) fn split_bom(s: &str) -> (&str, &str)`, `pub(crate) fn normalize_crlf_cow(s: &str) -> Cow<'_, str>`, `pub(crate) fn apply_replacements_to_original(original: &str, replacements: &[MatchedReplacement]) -> Result<String, String>`, `pub fn normalize_for_fuzzy_match(s: &str) -> String` (re-exported in `edit.rs`), `pub(crate) fn closest_line_hint(content: &str, old_norm: &str) -> Option<String>`.
  - `pub(crate) async fn atomic_case_rename_with_bytes(from_req: &Path, from_expected: &Path, to_req: &Path, to_expected: &Path, bytes: &[u8]) -> Result<(), String>` in `core::fs`.
  - `pub async fn with_file_mutation_queue_keys<F, Fut, T>(file_paths: &[PathBuf], f: F) -> T` in `file_mutation_queue`.

- [ ] **Step 1: Write failing unit tests in `core/text.rs`, `core/fs.rs`, and `file_mutation_queue.rs`**

Add tests:
- `apply_replacements_to_original_rejects_overlapping_or_out_of_bounds_without_panicking`.
- `atomic_case_rename_with_bytes_updates_actual_directory_entry_casing`: writes `"foo.rs"`, calls `atomic_case_rename_with_bytes` to `"Foo.rs"`, and asserts `std::fs::read_dir` lists `"Foo.rs"` (not `"foo.rs"`) with no leftover `.mehh-` temp/hop files.
- `multi_key_lock_acquires_sorted_deduplicated_order_without_deadlock`: concurrent `[a, b]` vs `[b, a, a]` tasks under 3s timeout, verifying positional key alignment and zero leaked map entries on drop/cancel.

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p mehh-tools multi_key_lock; cargo test -p mehh-tools atomic_case_rename`
Expected: FAIL to compile.

- [ ] **Step 3: Implement `core::text`, `atomic_case_rename_with_bytes`, and `with_file_mutation_queue_keys`**

- Move text helpers to `crates/mehh-tools/src/core/text.rs`, validate ascending non-overlapping `is_char_boundary` spans in `apply_replacements_to_original`, re-export `normalize_for_fuzzy_match` from `edit.rs`, and update `edit.rs:668` (`?`) + lines `921, 943` (`.unwrap()`).
- In `crates/mehh-tools/src/core/fs.rs`, implement `atomic_case_rename_with_bytes`: write `temp_path` via `write_temp_exclusive` + copy permissions from `from_resolved`, revalidate `targets_match` on both `from_req` and `to_req`, rename `from_resolved -> hop_path` (`.{name}.mehh-case-hop-{pid}-{uuid}`), rename `temp_path -> to_resolved` (if this fails, rename `hop_path -> from_resolved` and clean `temp_path` before returning `Err`), then remove `hop_path`.
- In `crates/mehh-tools/src/file_mutation_queue.rs`, implement `with_file_mutation_queue_keys` computing keys via `spawn_blocking` and locking sorted `BTreeSet` keys with `QueueCleanupGuard`s declared before guards.

- [ ] **Step 4: Run tests to verify GREEN**

Run: `cargo test -p mehh-tools file_mutation_queue; cargo test -p mehh-tools core::; cargo test -p mehh-tools edit::tests; cargo test -p mehh-tools --test test_edit_tool`
Expected: PASS.

---

### Task 2: Grammar-Tolerant `apply_patch` Parser & Minimal-Span 4-Tier Matcher

**Files:**
- Create: `crates/mehh-tools/src/apply_patch/mod.rs`
- Create: `crates/mehh-tools/src/apply_patch/parser.rs`
- Create: `crates/mehh-tools/src/apply_patch/matcher.rs`
- Modify: `crates/mehh-tools/src/lib.rs:1-30` (`pub mod apply_patch;`)

**Evidence:**
- Non-OpenAI models frequently emit `@@ -12,4 +12,5 @@ fn foo()` headers or multiple `*** Update File:` blocks for the same file; stripping optional unified-diff line numbers and merging pure `Update File` blocks avoids wasted retry turns.
- Replacing `Keep` context lines corrupts indentation/Unicode on fuzzy Tier 2–4 matches and breaks adjacent chunks sharing context lines; emitting `MatchedReplacement`s only for `Remove`/`Add` runs solves both.

**Interfaces:**
- Consumes: `crate::core::text::{apply_replacements_to_original, closest_line_hint, normalize_crlf_cow, normalize_for_fuzzy_match, split_bom, MatchedReplacement}`.
- Produces (in `mehh_tools::apply_patch`):
  - `pub enum ChunkLineOp { Keep(String), Remove(String), Add(String) }`
  - `pub struct UpdateChunk { pub change_context: Option<String>, pub ops: Vec<ChunkLineOp>, pub is_end_of_file: bool }`
  - `pub enum PatchHunk { AddFile { path: String, contents: String }, DeleteFile { path: String }, UpdateFile { path: String, move_to: Option<String>, chunks: Vec<UpdateChunk> } }`
  - `pub enum PatchPathOp { Add(String), Delete(String), Update(String), Move { from: String, to: String } }`
  - `pub fn parse_patch(input: &str) -> Result<Vec<PatchHunk>, String>`
  - `pub fn extract_patch_paths(input: &str) -> Result<Vec<PatchPathOp>, String>`
  - `pub fn extract_patch_input(params: &serde_json::Map<String, serde_json::Value>) -> Option<&str>`
  - `pub(crate) fn apply_update_chunks(original: &str, path_label: &str, chunks: &[UpdateChunk]) -> Result<String, String>`

- [ ] **Step 1: Write failing parser and matcher tests in `parser.rs` and `matcher.rs`**

Add tests:
- `parse_patch_handles_codex_grammar_fences_blank_context_unified_headers_and_merges_pure_updates`: tests `*** Begin Patch` / `*** End Patch`, outer markdown fence, `\r\n`, `" "` and bare `""` context lines, preserved trailing spaces on `+` lines, empty `Add File`, 0-chunk pure `Move to`, `@@ -10,4 +10,5 @@ fn target()` header normalization -> `Some("fn target()")`, merging two `*** Update File: src/a.rs` blocks into one 2-chunk `UpdateFile`, and literal `+*** End Patch` inside a chunk.
- `parse_patch_rejects_malformed_envelopes_conflicting_paths_nul_and_self_move`: rejects missing `*** End Patch`, zero hunks, NUL bytes, empty paths, `from == to`, and `Delete File: a.rs` + `Update File: a.rs`.
- `matcher_preserves_untouched_context_bytes_and_handles_overlapping_chunk_context`:
  1. File has tab indentation and smart quotes `“hello”` on context lines; patch sends spaces and `"hello"` on `Keep` lines -> Tier 4 matches, mutated line updates, and surrounding `Keep` lines retain exact tabs and `“hello”`!
  2. Two `@@` chunks 2 lines apart whose 3-line contexts overlap both succeed without overlap error.
  3. Out-of-order chunks (Chunk 1 edits line 20, Chunk 2 edits line 3) succeed via full-file fallback search and sort cleanly.
  4. BOM + CRLF + no-trailing-newline EOF (`*** End of File`) + pure insertion (`Remove` count 0) + `closest_line_hint` on mismatch all behave byte-accurately.

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p mehh-tools apply_patch`
Expected: FAIL to compile.

- [ ] **Step 3: Implement `parser.rs`, `matcher.rs`, and `apply_patch/mod.rs`**

- `parser.rs`: normalize `\r\n`/`\r` -> `\n` only; strip optional outer ```` ``` ```` fence; parse `ChunkLineOp::{Keep, Remove, Add}`; normalize `@@ -d[,d] +d[,d] @@ [rest]` headers; merge duplicate pure `UpdateFile` (`move_to.is_none()`) hunks on identical normalized lexical key while rejecting any conflicting duplicate path operations.
- `matcher.rs`: represent file lines as `LineSpan { start: usize, end_excl_nl: usize, end_incl_nl: usize, has_nl: bool, text: &str }`. Locate `match_start` for each chunk's `Keep`+`Remove` pattern via 4-tier `seek_sequence` from `cursor` (falling back to `0..lines.len()` when forward search misses). Walk `chunk.ops` tracking `file_line_idx`: group contiguous `Remove`/`Add` ops into minimal `MatchedReplacement`s (handling trailing-newline boundary when inserting/replacing at a line without `\n`), advance `cursor` to `last_mutated_file_line_idx`, sort `MatchedReplacement`s by `(start, end)`, verify `prev.end <= next.start`, and run `apply_replacements_to_original` + BOM prefix restoration.

- [ ] **Step 4: Run tests to verify GREEN**

Run: `cargo test -p mehh-tools apply_patch`
Expected: PASS.

---

### Task 3: Unified Transactional `EditUndoStore` (SHA-256 Guard + `clear()`) & `UndoEditTool`

**Files:**
- Modify: `crates/mehh-tools/src/undo_edit.rs:1-405`
- Modify: `crates/mehh-tools/src/edit.rs:680-720`
- Modify: `crates/mehh-tools/src/write.rs:195-215`
- Test: `crates/mehh-tools/src/undo_edit.rs` & `crates/mehh-tools/tests/test_undo_edit.rs`

**Evidence:**
- `crates/mehh-tools/tests/test_undo_edit.rs:125` constructs `FileSnapshot::Existed { bytes: Vec<u8>, timestamp_ms, target }` directly, so public `FileSnapshot` must stay untouched.
- `EditTool::execute` (`edit.rs:690`) and `WriteTool::execute` (`write.rs:197`) currently call `push_snapshot_with_key`; replacing with atomic `push_single_file_tx` records both per-file snapshot and 1-op `UndoTransaction` under a single `total_bytes` budget.

**Interfaces:**
- Consumes: `mehh_ai::sha256_bytes`, `with_file_mutation_queue_keys`, `atomic_write_checked`, `atomic_case_rename_with_bytes`, `resolve_write_target`, `targets_match`, `mehh_agent::INSPECTED_TARGETS_ARG`.
- Produces (in `mehh_tools::undo_edit`):
  - Public `FileSnapshot` unchanged; private `StoredSnapshot` holds `Arc<[u8]>` + `tx_id: Option<u64>`.
  - `pub enum UndoOp` (`RestoreExisted { queue_key, path, target, pre_bytes: Arc<[u8]>, expected_post_hash: Option<[u8; 32]> }`, `DeleteCreated { queue_key, path, target, post_hash: [u8; 32] }`, `RevertMove { from_key, to_key, from_path, to_path, from_target, to_target, pre_bytes: Arc<[u8]>, post_hash: [u8; 32] }`).
  - `pub struct UndoTransaction { pub id: u64, pub summary: String, pub ops: Vec<UndoOp> }` and `pub struct TransactionUndoReport { pub id: u64, pub summary: String, pub files_reverted: Vec<PathBuf>, pub diff: String }`.
  - `EditUndoStore::{clear, push_transaction, push_single_file_tx, peek_last_transaction_targets, has_transaction, undo_last_transaction}`.

- [ ] **Step 1: Write failing tests in `undo_edit.rs` and `tests/test_undo_edit.rs`**

Add tests:
- `undo_last_transaction_handles_delete_drift_clear_and_syncs_per_file_stack`: tests `RestoreExisted { expected_post_hash: None }` recreating deleted file + parent dir and refusing if recreated unless `force: true`; manual drift aborting 2-file tx cleanly unless `force: true`; `invalidate_file_with_key` pruning affected txs; single-file `undo_edit({ path })` pruning that op from the linked tx; `store.clear()` resetting `total_bytes == 0`, `snapshots`, and `transactions`.
- `undo_last_transaction_checks_revert_move_source_absence_and_case_only_rename`: tests cross-path `RevertMove` source-absence drift check and case-only `RevertMove` (`from_key == to_key`) restoring exact lowercase directory-entry casing via `atomic_case_rename_with_bytes`.
- `undo_edit_tool_supports_last_tx_rejects_conflicting_args_and_enforces_inspected_targets`: tests omitted `path`, `scope: "last_tx"`, rejecting `{ path: "a.txt", scope: "last_tx" }`, failing closed when `INSPECTED_TARGETS_ARG` is malformed or missing a late-pushed transaction's target, and preserving `undo_edit({ path })`.

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p mehh-tools undo_last_transaction; cargo test -p mehh-tools --test test_undo_edit`
Expected: FAIL to compile.

- [ ] **Step 3: Implement unified `EditUndoStore`, `EditTool`/`WriteTool` recording, and `UndoEditTool`**

- Implement private `Arc<[u8]>` + `tx_id` storage, `clear(&self)`, `push_transaction`, `push_single_file_tx`, `peek_last_transaction_targets`, and `undo_last_transaction(&self, path_policy: &PathPolicy, force: bool, inspected_targets: Option<&HashMap<String, PathBuf>>)` (ordering restores/writes before file removals, using `atomic_case_rename_with_bytes` for case-only `RevertMove`, rolling back on mid-undo I/O error).
- Wire `push_single_file_tx` into `EditTool::execute` (hashing `final_content.as_bytes()` before `spawn_blocking`) and `WriteTool::execute`.
- Extend `UndoEditTool::parameters()` and `execute()` (`path` optional, `scope`, `force`, fail-closed `INSPECTED_TARGETS_ARG` parsing).

- [ ] **Step 4: Run tests to verify GREEN**

Run: `cargo test -p mehh-tools undo_edit; cargo test -p mehh-tools --test test_undo_edit`
Expected: PASS.

---

### Task 4: Multi-Target TOCTTOU Plumbing (`mehh-agent`, `mehh-codemode`, `mehh-mcp`)

**Files:**
- Modify: `crates/mehh-agent/src/types.rs:117-131`
- Modify: `crates/mehh-agent/src/agent_loop.rs:871,912-921`
- Modify: `crates/mehh-codemode/src/tool.rs:42-53,241-256,468,594`
- Modify: `crates/mehh-mcp/src/tool_adapter.rs:899-901`
- Modify: `crates/mehh-coding-agent/src/agent_session/tools.rs:121-166`

**Evidence:**
- All existing `BeforeToolCallResult { ... }` literals across `mehh-agent` (`agent.rs:922`, `agent_loop.rs:1515,2117,2203,2485`) and `mehh-coding-agent` (`tool_inspection.rs:937..1052`) end with `..Default::default()`.
- `ToolCallInterceptor` has only 3 closures in the workspace: `codemode/src/tool.rs:468,594` and `agent_session/tools.rs:121`.

**Interfaces:**
- Consumes: `INSPECTED_TARGET_ARG`.
- Produces:
  - `pub const INSPECTED_TARGETS_ARG: &str = "__mehh_inspected_targets";` and `BeforeToolCallResult::approved_paths: Option<HashMap<String, PathBuf>>` in `mehh_agent::types`.
  - `#[derive(Debug, Clone, Default)] pub struct ApprovedTargets { pub single: Option<PathBuf>, pub multi: Option<HashMap<String, PathBuf>> }` returned by `mehh_codemode::ToolCallInterceptor`.

- [ ] **Step 1: Write failing tests in `mehh-agent`, `mehh-codemode`, and `mehh-mcp`**

- `agent_loop.rs`: `forged_inspected_targets_arg_is_stripped_before_hooks_and_tool`.
- `codemode/src/tool.rs`: `codemode_strips_forged_inspected_targets_and_binds_multi_targets`.
- `mcp/src/tool_adapter.rs`: assert `INSPECTED_TARGETS_ARG` is stripped alongside `INSPECTED_TARGET_ARG`.

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p mehh-agent forged_inspected_targets; cargo test -p mehh-codemode forged_inspected_targets; cargo test -p mehh-mcp inspected_target`
Expected: FAIL to compile.

- [ ] **Step 3: Implement multi-target stripping and binding across the 4 crates**

Add `INSPECTED_TARGETS_ARG` and `approved_paths`, strip before hooks/MCP/JS interceptors, and serialize `HashMap<String, PathBuf>` (`path -> target.to_string_lossy()`) into `INSPECTED_TARGETS_ARG` when `approved_paths` / `ApprovedTargets::multi` is `Some`.

- [ ] **Step 4: Run tests to verify GREEN**

Run: `cargo test -p mehh-agent; cargo test -p mehh-codemode; cargo test -p mehh-mcp`
Expected: PASS.

---

### Task 5: Grammar-Prompted `ApplyPatchTool` (Writes-Before-Deletes) & Fail-Closed Multi-Path Inspection

**Files:**
- Create: `crates/mehh-tools/src/apply_patch/tool.rs`
- Modify: `crates/mehh-tools/src/apply_patch/mod.rs`
- Modify: `crates/mehh-tools/src/lib.rs:1-30` (`pub use apply_patch::ApplyPatchTool;`)
- Modify: `crates/mehh-coding-agent/src/tool_inspection.rs:380-468,530-610,723-842,903-1063`
- Modify: `crates/mehh-coding-agent/src/permissions.rs:114-120,603-955`

**Evidence:**
- `crates/mehh-coding-agent/src/tool_inspection.rs:832-837` (`reload_policy`) overwrites `*perm = PermissionInspector::new_with_store(mode, store)`, so `UndoStoreSlot` MUST be re-attached there.
- `crates/mehh-coding-agent/src/tool_inspection.rs:947,980-991`: `approved_paths` must be refreshed under `approval_lock` right alongside `sec_verdict` / `perm_verdict` re-evaluation.

**Interfaces:**
- Consumes: `apply_patch::{parse_patch, extract_patch_paths, extract_patch_input, apply_update_chunks}`, `atomic_case_rename_with_bytes`, `with_file_mutation_queue_keys`, `EditUndoStore`, `INSPECTED_TARGETS_ARG`, `BeforeToolCallResult::approved_paths`.
- Produces:
  - `pub struct ApplyPatchTool` in `mehh_tools::apply_patch::tool` (with full `*** Begin Patch` grammar & example in `description()`).
  - `pub type UndoStoreSlot = Arc<std::sync::RwLock<Option<Arc<mehh_tools::EditUndoStore>>>>;` shared across `ToolInspectionManager`, `SecurityInspector`, and `PermissionInspector` (`ToolInspectionManager::set_undo_store`).
  - `PermissionStore::evaluate_with_undo_store(&self, ctx: &ToolInspectionContext, undo_store: Option<&UndoStoreSlot>) -> Option<InspectionVerdict>`.

- [ ] **Step 1: Write failing tests in `apply_patch/tool.rs` and `crates/mehh-coding-agent/tests/test_tool_inspection.rs` / `test_permissions.rs`**

Add tests:
- `apply_patch_multi_file_add_update_move_delete_with_bom_crlf_and_atomic_validation`: 4-file patch + verifies grammar rules in `tool.description()` + zero writes when hunk #2 fails Phase 1.
- `apply_patch_case_only_rename_changes_real_dir_entry_case_and_undoes`: renames `foo.rs` -> `Foo.rs` (BOM+CRLF), verifies `std::fs::read_dir` reports `"Foo.rs"`, and verifies `last_tx` undo restores `"foo.rs"` in `std::fs::read_dir`.
- `apply_patch_phase2_writes_before_deletes_and_rolls_back_on_commit_error`: Hunk #1 `Delete File a.rs` + Hunk #2 `Update File b.rs` (where `b.rs` fails in Phase 2 via target swap / read-only target) -> asserts `a.rs` was NEVER deleted and any earlier Phase 2 writes/created dirs are rolled back.
- `apply_patch_rejects_move_to_existing_target_and_incomplete_inspected_targets`.
- `security_and_permission_inspectors_fail_closed_across_all_apply_patch_paths`: malformed -> `Deny`; out-of-cwd + `.env` -> `Deny`; benign + out-of-cwd -> `RequireApproval` with multi-file preview; partial `AlwaysAllow` -> `None`; all-covered `AlwaysAllow` -> `Some(Allow)`; workspace `NeverAllow` on Hunk #2 -> `Deny`; `approved_paths` populated for all paths including `move_to`.
- `undo_edit_last_tx_respects_never_allow_out_of_cwd_and_survives_reload_policy`: unattached `undo_store` -> `Deny`; empty `undo_store` -> binds empty `approved_paths` map; `NeverAllow` glob -> `Deny`; out-of-cwd -> `RequireApproval`; survives `reload_policy`.

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p mehh-tools apply_patch; cargo test -p mehh-coding-agent --test test_tool_inspection; cargo test -p mehh-coding-agent --test test_permissions`
Expected: FAIL to compile (`ApplyPatchTool` missing).

- [ ] **Step 3: Implement `ApplyPatchTool` and fail-closed multi-path inspection**

- Implement `ApplyPatchTool` in `crates/mehh-tools/src/apply_patch/tool.rs` with grammar-rich `description()`, Phase 1 validation (`MAX_PATCH_FILE_BYTES = 50 MiB`, non-symlink `Delete`, non-existing `Add`/`Move to`), Phase 2 ordered commit (**2a** parent dirs -> **2b** all `atomic_write_checked` writes -> **2c** `atomic_case_rename_with_bytes` + `targets_match`-checked `remove_file`, with LIFO rollback + empty-dir cleanup), and `EditUndoStore` recording.
- Implement `UndoStoreSlot` + multi-path `SecurityInspector` + `PermissionStore::evaluate_with_undo_store` + `reload_policy` re-attachment + `approval_lock`-refreshed `approved_paths` + shared preview builder in `tool_inspection.rs` and `permissions.rs`.

- [ ] **Step 4: Run tests to verify GREEN**

Run: `cargo test -p mehh-tools apply_patch; cargo test -p mehh-coding-agent --test test_tool_inspection --test test_permissions --test test_approval_gate`
Expected: PASS.

---

### Task 6: Session/CLI/RPC Wiring, Session-Switch `undo_store.clear()`, TUI `/undo`, Docs & Verification

**Files:**
- Modify: `crates/mehh-tools/src/lib.rs:35-166,582-657`
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:131-178,373-480,763-771`
- Modify: `crates/mehh-coding-agent/src/system_prompt.rs:10-36,155-187`
- Modify: `crates/mehh-coding-agent/src/subagent/runner.rs:171-190`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:128-141`
- Modify: `crates/mehh-coding-agent/src/interactive/events/input.rs:403-420`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/mod.rs:37-68,360-482,1250-1283`
- Modify: `crates/mehh-coding-agent/src/rpc/mod.rs:400-410,712-725`
- Modify: `crates/mehh-cli/src/main.rs:34-99,1528-1608` & `crates/mehh-cli/src/bootstrap.rs:155-175`
- Modify: `FEATURE_MAP.md`
- Test: `crates/mehh-coding-agent/src/interactive/tests.rs`, `crates/mehh-coding-agent/src/rpc/tests.rs`, `crates/mehh-coding-agent/src/subagent/tests.rs`, `crates/mehh-cli/src/main.rs`

**Evidence:**
- `git grep todo_state` confirmed the exact 5 session-reset sites: `interactive/commands/mod.rs:469` (`/new`), `interactive/commands/mod.rs:1263` (`/import`), `interactive/events/input.rs:412` (`SelectorKind::Resume`), `rpc/mod.rs:404` (`RpcCommand::NewSession`), and `rpc/mod.rs:717` (`RpcCommand::SwitchSession`).
- Hardcoded tool counts & names live at `crates/mehh-tools/src/lib.rs:585-657` and `crates/mehh-cli/src/main.rs:1535-1608`; slash command count (`30`) lives at `FEATURE_MAP.md:18` and `/help` coverage is enforced by `interactive/tests.rs:3120`.

**Interfaces:**
- Consumes: `ApplyPatchTool`, `EditUndoStore::{clear, undo_last_transaction}`, `ToolInspectionManager::set_undo_store`.
- Produces:
  - `"apply_patch"` in `ALL_TOOL_NAMES` (default enabled; counts `11 -> 12`, `12 -> 13`, `10 -> 11`, `9 -> 10`), `select_coding_tools_with_web_and_undo`, `create_coding_tools_with_web_and_undo`.
  - `AgentSession::undo_store(&self) -> Arc<EditUndoStore>` and `pub async fn undo_last_edit(&self, force: bool) -> Result<mehh_tools::undo_edit::TransactionUndoReport, String>` (using `PathPolicy::Unrestricted`, matching `UndoEditTool::new`).
  - `/undo [--force]` in `BUILTIN_SLASH_COMMANDS`, `/help`, and `handle_slash_command` (guarded against `state.is_busy` and `PermissionMode::Chat`).

- [ ] **Step 1: Write failing tests for `/undo`, session-switch isolation, `files_touched`, and tool counts**

- `interactive/tests.rs`: `slash_undo_reverts_last_edit_handles_force_busy_chat_and_clears_on_session_reset` verifying `/undo` reverts an `apply_patch` transaction, refuses on drift until `/undo --force`, refuses when `state.is_busy == true` or in `PermissionMode::Chat`, and is cleared on `/new` and `/import` so prior-session files are never reverted.
- `rpc/tests.rs`: assert `new_session` and `switch_session` clear `session.undo_store()`.
- `subagent/tests.rs`: `collect_files_touched_includes_apply_patch_and_excludes_failed_calls` verifying `!tr.is_error` `details["files"]` extraction (including `from` + `path` on `Move`) and ignoring failed/denied tool calls.
- Update tool-count and ordered tool-name assertions in `crates/mehh-tools/src/lib.rs:583-657` and `crates/mehh-cli/src/main.rs:1528-1608`.

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p mehh-coding-agent slash_undo_reverts_last_edit; cargo test -p mehh-coding-agent collect_files_touched`
Expected: FAIL (`undo_last_edit` and `/undo` undefined).

- [ ] **Step 3: Wire session/CLI/RPC, `undo_store.clear()`, `<rules>`, `/undo`, and `FEATURE_MAP.md`**

- Add `"apply_patch"` to `ALL_TOOL_NAMES` and expose `select_coding_tools_with_web_and_undo` + `create_coding_tools_with_web_and_undo` in `crates/mehh-tools/src/lib.rs`.
- Attach `undo_store: Arc<EditUndoStore>` on `AgentSession`, call `inspection_manager.set_undo_store(...)`, add `"apply_patch"` + `"undo_edit"` to `has_core_tools`, expose `undo_store()` + `undo_last_edit(force)` (`PathPolicy::Unrestricted`), and share `agent_session.undo_store()` in `crates/mehh-cli/src/main.rs` + `bootstrap.rs`.
- Call `session.undo_store.clear()` at all 5 session-switch boundaries (`commands/mod.rs:469,1263`, `events/input.rs:412`, `rpc/mod.rs:404,717`).
- Add `"apply_patch"` to `system_prompt.rs::tool_summary` + `<rules>` preference rule, update `collect_files_touched` (`subagent/runner.rs`) and `args_summary` (`signals.rs`), add `/undo [--force]` to `BUILTIN_SLASH_COMMANDS`, `/help`, and `handle_slash_command`, and update `FEATURE_MAP.md` (listing `crates/mehh-tools/src/apply_patch/mod.rs`, `crates/mehh-tools/src/apply_patch/parser.rs`, `crates/mehh-tools/src/apply_patch/matcher.rs`, `crates/mehh-tools/src/apply_patch/tool.rs`, `crates/mehh-tools/src/core/text.rs` separately, adding `/undo`, and updating `30 -> 31` built-in slash commands).

- [ ] **Step 4: Run full Phase 1b verification suite**

Run:
`cargo test -p mehh-tools`
`cargo test -p mehh-agent`
`cargo test -p mehh-codemode`
`cargo test -p mehh-mcp`
`cargo test -p mehh-coding-agent --test test_tool_inspection --test test_permissions --test test_approval_gate --test test_tui_headless_e2e`
`cargo test -p mehh-coding-agent slash_undo_reverts_last_edit`
`cargo test -p mehh-coding-agent collect_files_touched`
`cargo test -p mehh-coding-agent rpc::tests`
`cargo test -p mehh-cli --test e2e_cli_rpc --test workspace_guardrails`
`cargo test -p mehh-cli tool_selection_flags`
`cargo clippy -p mehh-tools -p mehh-agent -p mehh-codemode -p mehh-mcp -p mehh-coding-agent -p mehh-cli --no-deps --lib --bins -- -D clippy::unwrap_used -D clippy::panic -D warnings`
`cargo clippy -p mehh-tools --no-deps --all-targets -- -D warnings`
Expected: All PASS with zero errors, zero warnings, and zero BOM violations.
