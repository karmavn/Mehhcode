# Audit Parts 4–10 Remediation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Remediate every codebase-verified security, logic, credential-lifecycle, concurrency, hot-path performance, dead-code, and safe deduplication finding from the Parts 4–6 and Parts 7–10 audits across `mehh-ai`, `mehh-tui`, `mehh-mcp`, `mehh-tools`, `mehh-coding-agent`, and `mehh-cli`.

**Architecture:** Group fixes into 14 self-contained, independently testable TDD tasks ordered by risk: Critical security & credential lifecycle first (Tasks 1–2), policy/permission/sandbox semantics (Task 3), compaction & interactive/session state integrity (Tasks 4–5), `mehh-tools` analyzer/web/find/grep/undo fixes & hot paths (Tasks 6–8), `mehh-mcp` & `mehh-tui` fixes (Task 9), post-edit/subagent/approval/audit & session-search/async slash commands (Tasks 10–11), Layer-0-compliant cross-crate & `mehh-coding-agent` deduplication/dead-code cleanup (Tasks 12–13), and workspace/anti-drift guardrail verification (Task 14).

**Tech Stack:** Rust workspace (`mehh-ai`, `mehh-tui`, `mehh-mcp`, `mehh-tools`, `mehh-coding-agent`, `mehh-cli`), Tokio, Reqwest, Regex, PowerShell 5.1 / `fastsh`.

**Spec:** User-supplied Parts 4–6 and Parts 7–10 audit reports, cross-verified on `HEAD = 30c70ba` (one commit ahead of `f03cd5a`, touching `mehh-ai` retry/lock deadline).

---

## Verified Triage — Non-Issues, False Positives & Deferred Items Excluded

Verified directly against live source files on `HEAD = 30c70ba` so no unnecessary or breaking edits are made:

- **`BUG-20` (`crates/mehh-cli/src/main.rs:406, 515`):** False positive — raw bytes are valid UTF-8 `\xe2\x80\x94` (`—`); the external report decoded UTF-8 bytes as Windows-1252.
- **`register_test_tool` (`crates/mehh-coding-agent/src/tool_search.rs:284`):** False positive — called by integration test `crates/mehh-coding-agent/tests/test_bm25_tool_search.rs:7, 14`; adding `#[cfg(test)]` breaks integration test compilation.
- **`P2-1` (`meter_overhead_tokens`) & `ATU-2`:** Unreachable in production — `enable_deferred_mcp_tools` (`agent_session/tools.rs:99-121`) always installs `ToolSearchTool::new_cache_invariant` (`activate = false`), so `dynamic_tools` never mutates mid-turn and KV prompt cache stays intact.
- **`CR-3`, `CE-2`, Skills Tầng 1, `"tool_finished"` UX (`signals.rs:468` / `render.rs:2802-2806`):** Already implemented or intentional tested UX (`test_subagent_finished_tool_row_does_not_repeat_status`).
- **`BUG-19` (`PermissionMode::Auto` outbound egress):** Deliberate contract (`commit 189bbd3b`) for unattended `--permission-mode auto`; left intact here and addressed safely via opt-in classifier in the Anthropic Harness Upgrades plan.
- **`OAuthProviderKind::Anthropic` (`commands/auth.rs:37`) & `AgentSignal::Finished` (`signals.rs:865`):** Required by exhaustive public enum / sync unit test harness.
- **3 monolithic file splits (`tool_inspection.rs`, `render.rs`, `commands/mod.rs`):** Deferred to a separate structural refactor after remediation lands to avoid `.agents/wiring_manifest.json` churn during bug-fix PRs.

## Global Constraints

- Workspace Clippy denies `unwrap_used`, `expect_used`, `panic`, and `await_holding_lock` in non-test code.
- Layer rules in `crates/mehh-cli/tests/workspace_guardrails.rs:276-313`: Layer 0 (`mehh-ai`, `mehh-execpolicy`, `mehh-sandbox`, `mehh-tui`) has ZERO internal `mehh-*` deps; Layer 2 (`mehh-mcp`, `mehh-tools`) depends only on `mehh-agent`, `mehh-ai`, `mehh-sandbox` (no cross-deps, no `mehh-tui`).
- Do not add or bump `Cargo.toml` dependencies (e.g., use existing `regex::bytes::Regex`, not a new `memchr` dep).
- Keep `.agents/wiring_manifest.json` (`legacy_verbatim_strip_files`, `sibling_families`, `tracked_registries`) in sync; verify `workspace_guardrails.rs` & `anti_drift_guardrails.rs`.
- Isolate env-mutating tests behind `ENV_MUTEX`/`ENV_LOCK` (`HOME`, `USERPROFILE`, `HOMEDRIVE`/`HOMEPATH`, provider keys).
- PowerShell 5.1 command chaining with `;` (never `&&`); targeted crate checks only (no `--release` or full-workspace runs).

## Review Focus

1. `/template arg @file.rs` with spaces/quotes in file content or `@image.png` must NOT be corrupted by `parse_command_args`, while `@.env` inside a template/skill body must NOT be expanded (Task 1).
2. `AgentEvent::MessageEnd` on a non-reasoning response (`thinking == ""`) must NOT call `state.item_mut(idx)` or bump `item_rev` (Task 5).
3. Multi-line arrow function / IIFE inside a JS/TS template literal `` `${(() => { const x = 1; return x; })()}` `` must NOT prematurely end the outer symbol or extract inner `function` in `analyze.rs` (Task 6).
4. `McpClient::enqueue_response` under channel saturation must NOT block `reader_handle` (preventing full-duplex stdio deadlock) and must bound fallback tasks (Task 9).
5. `EditUndoStore::evict_for_budget` with shared transaction `Arc<[u8]>` snapshots must keep `self.total_bytes` accurate inside the `while` loop so it never over-evicts the entire store (Task 8).

## File Map

- Create: `crates/mehh-coding-agent/src/file_lock.rs` — unified sync lock registry + bounded flock wait + Unix `0o700` dir creation (Task 13).
- Modify: `crates/mehh-ai/src/unicode.rs`, `crates/mehh-ai/src/oauth.rs`, `crates/mehh-ai/src/lib.rs` — shared UTF-8 safe truncation, union ANSI/CSI/OSC/C1/bidi sanitizer, canonical Windows verbatim strip (`oauth.rs`), and `user_home_dir` for Layer 2/3 crates (Task 12).
- Modify: `crates/mehh-sandbox/src/prepare.rs` — align local `home_dir` with `HOMEDRIVE`+`HOMEPATH` fallback and whitespace trimming (Task 12).
- Modify: `crates/mehh-tui/src/theme.rs` — `Theme::load_raw` + `Theme::fg` `ColorProfile::None`/`self.reset()` guard (Task 9).
- Modify: `crates/mehh-mcp/src/client.rs`, `crates/mehh-mcp/src/tool_adapter.rs`, `crates/mehh-mcp/src/transport.rs`, `crates/mehh-mcp/src/config.rs` — bounded async `enqueue_response`, `normalize_mime_base`, `WindowsStdioSpec` & `spawn_env_owned` cleanup, shared truncation/sanitizer/home-dir (Tasks 9, 12).
- Modify: `crates/mehh-tools/src/analyze.rs`, `crates/mehh-tools/src/edit.rs`, `crates/mehh-tools/src/apply_patch/matcher.rs`, `crates/mehh-tools/src/apply_patch/tool.rs`, `crates/mehh-tools/src/core/text.rs`, `crates/mehh-tools/src/core/index.rs`, `crates/mehh-tools/src/core/shell.rs`, `crates/mehh-tools/src/core/output.rs`, `crates/mehh-tools/src/core/context.rs`, `crates/mehh-tools/src/find.rs`, `crates/mehh-tools/src/grep.rs`, `crates/mehh-tools/src/undo_edit.rs`, `crates/mehh-tools/src/lib.rs`, `crates/mehh-tools/src/web/output.rs`, `crates/mehh-tools/src/web/fetch_tool.rs`, `crates/mehh-tools/src/web/html_markdown.rs`, `crates/mehh-tools/src/web/native/html_parse.rs`, `crates/mehh-tools/src/web/native/enrich.rs`, `crates/mehh-tools/src/web/native/sources.rs`, `crates/mehh-tools/src/web/native/rank.rs` (Tasks 5–8, 12).
- Modify: `crates/mehh-coding-agent/src/file_args.rs`, `crates/mehh-coding-agent/src/prompt_templates.rs`, `crates/mehh-coding-agent/src/skills.rs`, `crates/mehh-coding-agent/src/modes.rs`, `crates/mehh-coding-agent/src/permissions.rs`, `crates/mehh-coding-agent/src/settings.rs`, `crates/mehh-coding-agent/src/compaction.rs`, `crates/mehh-coding-agent/src/branch_summarization.rs`, `crates/mehh-coding-agent/src/agent_session/mod.rs`, `crates/mehh-coding-agent/src/agent_session/compaction.rs`, `crates/mehh-coding-agent/src/agent_session/prompt.rs`, `crates/mehh-coding-agent/src/agent_session/tests.rs`, `crates/mehh-coding-agent/src/post_edit_check.rs`, `crates/mehh-coding-agent/src/subagent/runner.rs`, `crates/mehh-coding-agent/src/audit.rs`, `crates/mehh-coding-agent/src/tool_inspection.rs`, `crates/mehh-coding-agent/src/session/mod.rs`, `crates/mehh-coding-agent/src/session/storage.rs`, `crates/mehh-coding-agent/src/session_search.rs`, `crates/mehh-coding-agent/src/interactive/events/mod.rs`, `crates/mehh-coding-agent/src/interactive/events/tasks.rs`, `crates/mehh-coding-agent/src/interactive/events/signals.rs`, `crates/mehh-coding-agent/src/interactive/events/input.rs`, `crates/mehh-coding-agent/src/interactive/commands/mod.rs`, `crates/mehh-coding-agent/src/interactive/commands/auth.rs`, `crates/mehh-coding-agent/src/interactive/commands/settings_ui.rs`, `crates/mehh-coding-agent/src/interactive/commands/autocomplete.rs`, `crates/mehh-coding-agent/src/interactive/state.rs`, `crates/mehh-coding-agent/src/interactive/tests.rs`, `crates/mehh-coding-agent/src/lib.rs`, `crates/mehh-coding-agent/src/models_config.rs`, `crates/mehh-coding-agent/src/trust.rs`, `crates/mehh-coding-agent/src/auth.rs`, `crates/mehh-coding-agent/src/system_prompt.rs`, `crates/mehh-coding-agent/tests/test_agent_session_governance.rs` (Tasks 1–5, 10–13).
- Modify: `crates/mehh-cli/src/main.rs`, `crates/mehh-cli/src/bootstrap.rs`, `crates/mehh-cli/tests/anti_drift_guardrails.rs` (Tasks 1, 13).
- Modify: `.agents/wiring_manifest.json` (`legacy_verbatim_strip_files` removal of `crates/mehh-mcp/src/config.rs`, Task 12).

---

### Task 1: Fix `@file` 32 MiB Aggregate Cap, Argument-Only Expansion & Path Policy (`BUG-01`, `BUG-02`)

**Files:**
- Modify: `crates/mehh-coding-agent/src/file_args.rs:15-95` (`lib.rs:51` already has `pub use file_args::*;`)
- Modify: `crates/mehh-coding-agent/src/modes.rs:101, 131`
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:344-367, 1293, 1321, 1341`
- Modify: `crates/mehh-coding-agent/src/prompt_templates.rs:20-69, 300-350`
- Modify: `crates/mehh-coding-agent/src/skills.rs:289-340`
- Modify: `crates/mehh-coding-agent/src/interactive/events/tasks.rs:11-88, 420-435, 910`
- Modify: `crates/mehh-coding-agent/src/interactive/events/mod.rs:480-510, 1969`
- Modify: `crates/mehh-coding-agent/src/interactive/events/input.rs:1475-1500`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/mod.rs:1570-1590`
- Modify: `crates/mehh-coding-agent/src/interactive/tests.rs:1780, 1798, 1811, 6123, 6129, 7896, 11488, 11675`
- Modify: `crates/mehh-cli/src/main.rs:805-830`

**Interfaces:**
- Produces: `pub fn process_file_arguments_with_policy(cwd: &Path, tokens: &[String], total_bytes: &mut u64, policy: Option<&PathPolicy>) -> Result<ProcessedPromptArgs>` in `file_args.rs` (already re-exported via `lib.rs:51`); `prepare_prompt_content_with_expand(..., expand_input: bool)` & `prompt_content_with_expand(..., expand_input: bool)` in `agent_session/prompt.rs`; `run_print_mode_content_pre_expanded` in `modes.rs`.

- [ ] **Step 1: Write failing tests**
  - In `crates/mehh-coding-agent/src/interactive/events/tasks.rs` (or `interactive/tests.rs`): `expand_prompt_with_files_enforces_32mib_total_across_multiple_tokens` — create two 17 MiB files (`@a.bin` / `@a.txt` + `@b.txt` via test cap or 20 MiB image + 15 MiB image), expand `"@a.png @b.png"`, and assert `Err` mentioning total attachment limit (`MAX_TOTAL_ATTACHMENT_BYTES`).
  - In `crates/mehh-coding-agent/src/file_args.rs`:
    1. `process_file_arguments_rejects_protected_paths_and_untrusted_escapes` — assert `@.env`, `@.mehh/settings.json`, and `../outside.txt` under `PathPolicy::WorkspaceOnly(vec![cwd])` return `Err`.
    2. `template_expansion_does_not_expand_body_at_refs_or_corrupt_user_file_args` — a template containing `@.env` in its body and `$1` receives user arg `@src/sample.txt` whose contents contain spaces and quotes (`"hello world"`). Assert `@.env` stays literal text (not read from disk) and `$1` receives the intact `<file name="src/sample.txt">..."hello world"...</file>` block without `parse_command_args` splitting its contents.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib expand_prompt_with_files_enforces_32mib` ; `cargo test -p mehh-coding-agent --lib process_file_arguments_rejects_protected`
  - Expected: FAIL (`total_bytes` resets per token; `file_args.rs` opens `.env` directly; `expand_input` runs before `@file` expansion).
- [ ] **Step 3: Implement bounded, policy-checked, user-arg-only `@file` expansion**
  - In `file_args.rs`, add `pub fn process_file_arguments_with_policy(cwd, tokens, total_bytes: &mut u64, policy: Option<&PathPolicy>)`: when `full_path.is_file()`, canonicalize `full_path` into `canon_path` and reject with `Err` if `crate::tool_inspection::is_protected_resolved_path` matches **either** pre-canonical `full_path` **or** `canon_path`, and enforce `policy.validate(&canon_path)` (or delegate directly via `resolve_read_path` before `File::open`) so in-workspace symlinks pointing outside the workspace cannot bypass `PathPolicy`. Non-existent `@username` tokens remain literal text, while existing protected or out-of-policy paths (`@.env`, `@../outside.txt`, or in-workspace symlink -> `../outside.txt`) return `Err` without opening or reading them. Delegate `process_file_arguments` to it.
  - In `tasks.rs::expand_prompt_with_files`, maintain a single `let mut total_bytes = 0u64;` across the `@path` token loop and pass `policy` (keep `expand_prompt_with_files(cwd, text)` delegating to `expand_prompt_with_files_with_policy(cwd, text, None)` so existing `interactive/tests.rs` calls stay compatible, and update `interactive/tests.rs:11488, 11675` if `start_turn_preparation` signature changes).
  - Fix spaced `@"my file.txt"` / `@'my file.txt'` and template/skill expansion: expose a `prompt_templates.rs` parser returning `(&PromptTemplate, Vec<String>)` (allowing `current == "@"` for single quotes at `L41`); expand each `@`-prefixed arg directly with `process_file_arguments_with_policy` (collecting image blocks and substituting `<file>...</file>` or `""` before `substitute_args`, never passing post-`parse_command_args` strings back through a whitespace scanner); for `/skill:<name> <raw_args>`, scan `raw_args` with `expand_prompt_with_files_with_policy` before assembling `<skill>`; pass owned pre-parsed/pre-expanded data into `tasks.rs::start_turn_preparation` (`tokio::spawn` cannot borrow `&session`). Add `prepare_prompt_content_with_expand(..., expand_input: bool)` & `prompt_content_with_expand(..., expand_input: bool)` in `agent_session/prompt.rs` (keeping existing methods delegating with `true`), call `prepare_prompt_content_with_expand(..., false)` at `tasks.rs:910` (fixing interactive `//literal`), and in print mode (`main.rs:811, 820`) use `&args.prompt[1..]` directly when `args.prompt[0]` matches a `/template` and route via `modes.rs::run_print_mode_content_pre_expanded` so `self.expand_input` never re-runs `parse_command_args` over `<file>` blocks.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib file_args` ; `cargo test -p mehh-coding-agent --lib template_expansion_does_not_expand_body_at_refs`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/src/file_args.rs crates/mehh-coding-agent/src/prompt_templates.rs crates/mehh-coding-agent/src/skills.rs crates/mehh-coding-agent/src/modes.rs crates/mehh-coding-agent/src/agent_session/prompt.rs crates/mehh-coding-agent/src/agent_session/mod.rs crates/mehh-coding-agent/src/interactive/ crates/mehh-cli/src/main.rs`
  - `git commit -m "fix(security): enforce 32MiB cap, PathPolicy, and user-only [USER_0] expansion"`

---

### Task 2: Sync `auxiliary_target` Credential Lifecycle, Model Resolution & Async Auth Refresh (`P0-1`, `BUG-15`, `BUG-16` part A)

**Files:**
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:595-623, 765-775, 1635-1640, 1690-1700, 2070-2080, 2207-2335, 2497-2551`
- Modify: `crates/mehh-coding-agent/src/agent_session/compaction.rs:174-199`
- Modify: `crates/mehh-coding-agent/src/interactive/events/tasks.rs:158-250, 319-341, 371-383, 551-583, 658`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:663-675, 711, 963-1035`
- Modify: `crates/mehh-coding-agent/src/interactive/tests.rs:6495, 8425, 12386`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/settings_ui.rs:1395-1408`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/auth.rs:68-109`
- Modify: `crates/mehh-coding-agent/src/auth.rs` (expose shared `StoredCredential` extractor)

**Interfaces:**
- Consumes: `mehh_ai::oauth::CredentialStore` + `FileCredentialStore::for_path(path: impl Into<PathBuf>).read(provider).await` in `auth.rs`.
- Produces: `pub(crate) fn extract_credential_api_key(cred: &StoredCredential, provider: &str, now_ms: i64) -> Option<String>` in `auth.rs`; `new_auxiliary_api_key: Option<(String, Option<String>)>` (or `refreshed_keys: Vec<(String, Option<String>)>`) on `ReadyForTurnPayload` in `AgentSignal::ReadyForTurn(Box<ReadyForTurnPayload>)`.

- [ ] **Step 1: Write failing tests**
  - In `crates/mehh-coding-agent/src/agent_session/tests.rs`:
    1. `auxiliary_target_tracks_set_explicit_clear_and_refresh_api_key` — set `auxiliary_target` on same provider as Lead, call `set_explicit_api_key`, verify `pick_eligible_summarization_candidate` returns the explicit key (not stale disk key); call `clear_provider_api_keys`, verify `auxiliary_target.api_key` is `None`; call `ensure_api_key` after OAuth refresh, verify `auxiliary_target.api_key` updates.
    2. `auxiliary_and_worker_model_resolve_known_family_prefixes` — verify `/settings auxiliary_model` and `resolve_auxiliary_from_registry` / `worker_model` resolution accept family/prefix specs via `resolve_or_infer_known_family`.
  - In `crates/mehh-coding-agent/src/interactive/commands/auth.rs` tests: `refresh_session_api_key_checks_oauth_expiry_and_env_fallback` — expired OAuth token returns `None` instead of stale `access`; `StoredCredential::ApiKey { env: Some(...) }` resolves via env fallback; `auth.json` key still overrides ambient env var.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib auxiliary_target_tracks` ; `cargo test -p mehh-coding-agent --lib refresh_session_api_key_checks`
  - Expected: FAIL (`auxiliary_target.api_key` retains revoked/stale keys; `reg.resolve` rejects family names; expired OAuth token returned).
- [ ] **Step 3: Implement lockstep lifecycle sync, model resolution, and async credential refresh**
  - In `agent_session/mod.rs`, update `self.auxiliary_target` in lockstep across `set_api_key`, `set_worker_api_key_for_provider`, `clear_provider_api_keys`, `set_explicit_api_key`, `set_model` (when switching providers with `was_explicit`, clear stale `aux.api_key` and worker key on the old provider without reloading disk targets), and `ensure_api_key` (both same-provider and cross-provider); verify `set_config_paths` (`L1635-1640`, already calls `refresh_auxiliary_target()`) with a test; switch `resolve_auxiliary_from_registry` (`L1693`) and `worker_model` resolution (`L770, L2074`) to `resolve_or_infer_known_family`.
  - Fix `candidate_key` vs `self.api_key` precedence when `has_explicit_api_key && is_same_provider` across ALL 4 sites: `agent_session/compaction.rs:174-199`, `interactive/events/tasks.rs:158-250`, `tasks.rs:319-341` (`snapshot_worker_target`, passing `has_explicit_key`), and `tasks.rs:371-383`. Propagate cross-provider `Resolved(None)` revocations (do not drop at `tasks.rs:229-238`) via `ReadyForTurnPayload` (`signals.rs:663-675, 711`, updating all 5 literal/destructure sites at `tasks.rs:658`, `signals.rs:998`, `interactive/tests.rs:6495, 8425, 12386`), and route lead/worker/auxiliary refreshes in `signals.rs:963-980, 1025-1035` through one shared sync helper.
  - Update `settings_ui.rs:1399` to `reg.resolve_or_infer_known_family(val, None)`.
  - In `commands/auth.rs::refresh_session_api_key`, resolve `crate::auth::default_auth_path()` when `auth_file` is `None` (handling missing `HOME` consistently with `load_auth_entries`), import `mehh_ai::oauth::CredentialStore`, read asynchronously via `FileCredentialStore::for_path(resolved_path).read(provider).await` (maintaining `auth.json` > ambient env precedence), extract key via `auth::extract_credential_api_key(..., now_ms: i64)` (shared with `try_resolve_api_key` at `auth.rs:625-638`, checking OAuth expiry, whitespace, and `env` map fallback), and update `lead`, `worker`, and `auxiliary_target`.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib auxiliary_target` ; `cargo test -p mehh-coding-agent --lib refresh_session_api_key`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/src/agent_session/mod.rs crates/mehh-coding-agent/src/agent_session/compaction.rs crates/mehh-coding-agent/src/interactive/events/tasks.rs crates/mehh-coding-agent/src/interactive/events/signals.rs crates/mehh-coding-agent/src/interactive/commands/settings_ui.rs crates/mehh-coding-agent/src/interactive/commands/auth.rs crates/mehh-coding-agent/src/auth.rs`
  - `git commit -m "fix(auth): sync auxiliary_target credential lifecycle, family resolution, and async refresh"`

---

### Task 3: Fix Sandbox Reload Ratchet, Session Permission Precedence & Settings Escalation Guard (`P0-2`, `BUG-03`, `BUG-18`)

**Files:**
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:975-1043, 1145-1260, 2013-2023`
- Modify: `crates/mehh-coding-agent/src/permissions.rs:1660-1671`
- Modify: `crates/mehh-coding-agent/src/settings.rs:654-673, 1643-1662`

- [ ] **Step 1: Write failing tests**
  - In `agent_session/tests.rs`: `allow_session_domain_works_after_allowlist_reload` — load `Allowlist` config with `["github.com"]`, call `reload()`, call `allow_session_domain("crates.io")`, assert `Ok("crates.io")` AND `effective_sandbox_config().allowed_domains.contains("crates.io")`, while a reloaded disk config adding `"evil.example"` remains clamped; also assert explicitly that interactive `/sandbox strict off` overrides `reload_sandbox_ratchet.strict = true` while `min_denied_domains` from disk/ratchet stays enforced in `cfg.denied_domains` so `allow_session_domain` cannot bypass denied domains.
  - In `permissions.rs`: `session_always_allow_overrides_equal_specificity_global_ask_before` — global rule `AskBefore` for `bash(git *)`, session rule `AlwaysAllow` for `bash(git *)`, assert `evaluate(...)` returns `Allow` (while global `NeverAllow` still returns `Deny`).
  - Update `settings.rs:1643-1662` test: assert `global = Minimal` + `local = Auto` clamps `merged_min.harness_profile` to `Minimal` and leaves `merged_min.auto_verify == None` (not `Some(false)`).
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib allow_session_domain_works_after_allowlist_reload` ; `cargo test -p mehh-coding-agent --lib session_always_allow_overrides_equal_specificity`
  - Expected: FAIL (`crates.io` silently stripped by post-override ratchet; `AskBefore` beats `AlwaysAllow`).
- [ ] **Step 3: Implement base-only reload ratchet, 4-tuple scope tie-break, and `harness_profile` clamping**
  - In `agent_session/mod.rs`: in `apply_reload_sandbox_ratchet` (`L869-874`), change `if cfg.network == NetworkMode::Allowlist` -> `if cfg.network != NetworkMode::Full` so base/disk domains are intersected even before CLI `--allow-domain` auto-promotion at `L1017-1025`. In `compute_effective_sandbox_config` (`L975-1043`), apply `reload_sandbox_ratchet` to the **base** config (`compute_base_sandbox_config(true, false)` at `L981`) *before* `session_sandbox_overrides` and `session_allowed_domains`, and set `if cfg.network != mehh_sandbox::NetworkMode::Off { explicit_net_off = false; }` right before returning (`L1040`). Keep `set_sandbox_network_setting` (`L1150-1152`) clearing `max_allowed_domains` **only** on `NetworkMode::Full` (never on `Off`/`Allowlist`).
  - In `permissions.rs::evaluate_inner` (`L1660-1667`), where `NeverAllow` has already been enforced fail-closed, compare only the 4-tuple scope `(is_filtered, both_filtered, exact_tool, prefix_len)` so `ss_scope >= gs_scope` lets `session_pass` win (leaving `action_rank` inside `evaluate_rule_slice` intact).
  - In `settings.rs:654-673`, clamp `local.harness_profile = None` when `global.harness_profile == Some(HarnessProfile::Minimal) && matches!(local.harness_profile, Some(HarnessProfile::Auto | HarnessProfile::Guided))` **before** `if !global_allows_level1` (so `{ harness_profile: Minimal, auto_verify: true }` stays protected), while keeping `if !global_allows_level1` for `global = None/Auto` + `local = Guided`.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib reload_sandbox_ratchet` ; `cargo test -p mehh-coding-agent --lib permissions::tests` ; `cargo test -p mehh-coding-agent --lib settings::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/src/agent_session/mod.rs crates/mehh-coding-agent/src/agent_session/tests.rs crates/mehh-coding-agent/src/permissions.rs crates/mehh-coding-agent/src/settings.rs`
  - `git commit -m "fix(policy): apply reload ratchet before session overrides, fix session rule precedence and profile clamp"`

---

### Task 4: Fix Compaction Path Normalization, `undo_edit`, Orphan Cleanup, Succeeded-Only File Ops & MOIM Preservation (`BUG-04`, `BUG-05`, `BUG-11`, `P1-3`, `P2-3`, Dead #3)

**Files:**
- Modify: `crates/mehh-coding-agent/src/session/mod.rs:22-23` (`pub(crate) use projection::clean_orphaned_tool_pairs;`)
- Modify: `crates/mehh-coding-agent/src/compaction.rs:788-805, 902-970, 1194-1298, 1453-1542, 1869-1927, 2062-2128, 2374-2375`
- Modify: `crates/mehh-coding-agent/src/branch_summarization.rs:373-408, 836-916`
- Modify: `crates/mehh-coding-agent/src/agent_session/compaction.rs:300-370, 388-470, 728-745, 842-854`
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:1304-1315`
- Modify: `crates/mehh-coding-agent/src/agent_session/tests.rs:3368`

- [ ] **Step 1: Write failing tests**
  - In `crates/mehh-coding-agent/src/compaction.rs`:
    1. `epoch_masking_invalidates_dot_slash_reads_and_undo_edit_last_tx` — `read("./src/a.rs")` followed by `undo_edit(scope="last_tx")` with `ToolResult.details` `{"files":[{"op":"update","path":"src/a.rs"}]}` marks the prior `read` stale.
    2. `prepare_compaction_cleans_orphaned_tool_calls_hidden_by_context_edit` — `ToolCall` whose `ToolResult` is hidden by a `ContextEdit` is stripped from `messages_to_summarize`.
    3. Update synthetic tests (`compaction.rs:1453-1542, 2374-2375`, `branch_summarization.rs:373-408, 836-916`) to pair `ToolCall`s with non-error `ToolResult`s, update standalone-`ToolResult` tests (`compaction.rs:1869-1927, 2062-2128`) to include matching `ToolCall` blocks, and add `collect_read_and_modified_files_ignores_uncompleted_tool_calls`.
  - In `crates/mehh-coding-agent/src/agent_session/compaction.rs`:
    1. `oversized_kept_tool_result_preserves_trailing_moim_and_records_savings` — oversized kept `ToolResult` ending with `<working_checklist>...</working_checklist>` (up to 4096 bytes) is truncated without slicing the MOIM block and increments `self.context_savings`.
    2. `run_proactive_compaction_refreshes_api_key_when_called_directly` — verifies `ensure_api_key(None)` runs when `prepare_proactive_compaction()` returns `Some`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib epoch_masking_invalidates_dot_slash` ; `cargo test -p mehh-coding-agent --lib oversized_kept_tool_result_preserves`
  - Expected: FAIL.
- [ ] **Step 3: Implement compaction fixes and deduplicate `run_prepared_compaction`**
  - In `session/mod.rs`: re-export `pub(crate) use projection::clean_orphaned_tool_pairs;`.
  - In `src/compaction.rs`: use `normalized_file_tracking_key(p.trim())` (also normalizing raw paths returned by `extract_files_from_tool_result_details(tr)`), add `"undo_edit"` to `extract_paths_for_tool_call` (`L1203`) and mutation tracking, prefer `extract_files_from_tool_result_details(tr)` for `apply_patch`/`undo_edit` (falling back to `ToolCall` and `tr.tool_name.as_str()` when `details`/`call_meta` is `None`), call `clean_orphaned_tool_pairs` before `if messages_to_summarize.is_empty()` in `prepare_compaction_with`, and switch `collect_read_and_modified_files` to a `succeeded_ids` allowlist matching `subagent/runner.rs`.
  - In `agent_session/compaction.rs`: parameterize the truncation notice on `truncate_text_with_byte_caps` (keeping `"[... pruned oversized old tool output ...]"` for pruning vs `"[... truncated oversized tool output (...) during overflow recovery ...]"` for overflow recovery so existing tests stay green), and ensure activation threshold (`max_tool_chars`) and `head_bytes`/`tail_bytes` use consistent units (converting consistently so multi-byte UTF-8 outputs do not diverge between trigger and slice); route `collect_oversized_kept_tool_result_edits` through `truncate_text_with_byte_caps` (preserving `trailing_closed_moim_span`, returning `(target_id, content, raw_bytes, sent_bytes)` so `truncate_oversized_kept_tool_results_async` records `context_savings`, and clarifying the `4_000` char cap comment while keeping `0..comp_pos` aligned with `build_context_messages()`); have `run_proactive_compaction` call `ensure_api_key(None)` only when `prepare_proactive_compaction()` yields `Some` (with an internal helper for `prompt_content`); delegate `run_prepared_compaction` (`L842-854`) to `apply_prepared_compaction_async`; remove unused sync `truncate_oversized_kept_tool_results` (`L728`), and if removing `apply_prepared_compaction` (`L317`), update `agent_session/tests.rs:3368` to `apply_prepared_compaction_async(...).await` and delete orphaned `append_compaction_entry` (`L300`) while keeping `persist_working_checklist_after_compaction` (`tests.rs:3963`).
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib compaction::tests` ; `cargo test -p mehh-coding-agent --lib branch_summarization::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/src/session/mod.rs crates/mehh-coding-agent/src/compaction.rs crates/mehh-coding-agent/src/branch_summarization.rs crates/mehh-coding-agent/src/agent_session/`
  - `git commit -m "fix(compaction): normalize paths, handle undo_edit, clean orphans, preserve MOIM"`

---

### Task 5: Fix Interactive/Prompt Loop Races, `MessageEnd` Cache Invalidation, OAuth Worker Refresh & Tool Wiring (`BUG-06`, `BUG-07`, `BUG-08`, `BUG-12`, `P1-4`, `P2-2`, `P2-6`)

**Files:**
- Modify: `crates/mehh-coding-agent/src/interactive/state.rs:505, 961`
- Modify: `crates/mehh-coding-agent/src/interactive/events/mod.rs:169-193, 454-497, 711-747, 2096-2168`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:314-335, 884-943, 1068-1215, 1644-1660, 1739-1846`
- Modify: `crates/mehh-coding-agent/src/interactive/tests.rs:75, 2688, 6540, 8326, 8594, 10630, 10655`
- Modify: `crates/mehh-coding-agent/src/agent_session/prompt.rs:461-470, 534-536, 967-993, 1326-1400`
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:251-254, 1747-1753, 2131-2149`
- Modify: `crates/mehh-coding-agent/tests/test_agent_session_governance.rs:78`
- Modify: `crates/mehh-tools/src/lib.rs:99-113`

- [ ] **Step 1: Write failing tests**
  - `overflow_retry_streak_allows_bounded_multi_turn_compactions` in `signals.rs` & `agent_session/prompt.rs` (allows up to `MAX_OVERFLOW_RETRIES = 3`, resets on clean assistant turn, stops after cap).
  - `dispatch_foreground_prompt_defers_while_mcp_reconnect_handle_is_active` & `drain_signals_before_input_does_not_clobber_turn_running_on_turn_ended_plus_mcp_startup`.
  - `message_end_on_non_reasoning_response_does_not_bump_item_rev` (Review Focus #2: `thinking == ""` and no `Thinking` blocks -> `item_rev` unchanged and `streaming_md` preserved).
  - `prepare_next_turn_refreshes_cross_provider_worker_under_explicit_lead_key_and_clears_on_ok_none`.
  - `refresh_web_tools_recognizes_powershell_as_core_tool`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib message_end_on_non_reasoning_response` ; `cargo test -p mehh-coding-agent --lib dispatch_foreground_prompt_defers_while_mcp_reconnect`
  - Expected: FAIL.
- [ ] **Step 3: Implement loop, cache, OAuth, slot, and `ALL_TOOL_NAMES` fixes**
  - Replace `overflow_retried: bool` with `overflow_retry_streak: u8` (`MAX_OVERFLOW_RETRIES = 3`, updating `interactive/tests.rs:75, 2688`), resetting on clean non-error turn in both `signals.rs` and `agent_session/prompt.rs` (converting `prompt_content` to a bounded loop accumulating Case B `combined_prefix` and handling 1-message immediate Case B continuation overflows in both `signals.rs` and `prompt.rs`).
  - In `events/mod.rs::dispatch_foreground_prompt`, defer to `pending_startup_prompt` whenever `mcp_connecting || pending_mcp_reconnect.is_some() || mcp_reconnect_handle.is_some()`; thread `&mut turn_running` and `&mut background_busy` directly into `drain_agent_signals_report_async` (and `drain_agent_signals_async`, updating `interactive/tests.rs:6540, 8326, 8594, 10630, 10655`), removing the post-drain `apply_running_transition` clobber in `drain_signals_before_input` and deleting dead `apply_running_transition` (`L182-193`); extract shared helpers for the 4 MCP reconnect branches and 3 error cleanup blocks (`Failed`/`PrepFailed`/`PrepAborted`).
  - In `signals.rs::MessageEnd`, check immutably via `a.content.iter().any(|b| matches!(b, AssistantContentBlock::Text(t) if !t.text.is_empty()))` (without allocating `a.text_content()`) and non-empty thinking blocks before calling `state.item_mut(idx)`, and remove `let _ = changed;`.
  - In `agent_session/prompt.rs::prepare_next_turn`, gate explicit-key skip on `has_explicit_api_key && next_model.provider.eq_ignore_ascii_case(&lead_provider)` and handle `Ok(None)` ONLY when `current_key.is_some()` (guard `if current_key.is_some()` before clearing the stale key and emitting `AgentLoopTurnUpdate` so keyless local/loopback models with `current_key == None` do not emit a redundant empty `AgentLoopTurnUpdate` every turn); clone `Option<Arc<dyn ApprovalHandler>>` out of `mehh_ai::read_recover(&self.approval_handler_slot)` into a local **before** `.await`ing `inspect_and_authorize_cancellable` (Clippy `await_holding_lock`), grep `.approval_handler` across the entire workspace to confirm no remaining readers/writers, drop duplicate `pub approval_handler` in `agent_session/mod.rs`, and update `tests/test_agent_session_governance.rs:78` to `session.set_approval_handler(...)`.
  - Make `mehh_tools::ALL_TOOL_NAMES` `pub const` and use `ALL_TOOL_NAMES.contains(&t.name())` in `refresh_web_tools`.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib interactive::tests` ; `cargo test -p mehh-coding-agent --lib agent_session::tests` ; `cargo test -p mehh-coding-agent --test test_agent_session_governance`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-tools/src/lib.rs crates/mehh-coding-agent/src/interactive/ crates/mehh-coding-agent/src/agent_session/ crates/mehh-coding-agent/tests/test_agent_session_governance.rs`
  - `git commit -m "fix(agent): fix overflow streak, MCP reconnect race, MessageEnd cache, worker OAuth, and ALL_TOOL_NAMES"`

---

### Task 6: Fix `analyze.rs` `${...}` Template Masking, `repo_map` Doc, `apply_patch` Schema & `edit.rs` `LineSpan` Hot Path (`P1-1`, `P2-4`, `P2-5`, `HotPath #1`, `HotPath #2`, `Dup #1`, `Dup #2`)

**Files:**
- Modify: `crates/mehh-tools/src/analyze.rs:150-505, 660-745, 1172-1174`
- Modify: `crates/mehh-tools/src/apply_patch/tool.rs:988-998`
- Modify: `crates/mehh-tools/src/core/text.rs`
- Modify: `crates/mehh-tools/src/apply_patch/matcher.rs:7-35`
- Modify: `crates/mehh-tools/src/edit.rs:221-249, 804-889`

**Interfaces:**
- Produces: `pub(crate) struct LineSpan` and `pub(crate) fn split_lines_with_offsets(content: &str) -> Vec<LineSpan>` in `crates/mehh-tools/src/core/text.rs`.

- [ ] **Step 1: Write failing tests**
  - In `crates/mehh-tools/src/analyze.rs`:
    1. `js_template_literal_with_interpolation_does_not_swallow_next_declaration` — put `export const s = \`hi ${x}\`;` and `export function after() {}` on separate `\n` lines (`TS_SYMBOL_RE` is line-start anchored).
    2. `js_template_literal_with_multiline_iife_does_not_split_or_extract_inner_fn` (Review Focus #3) — put `function inner() {}` and `export function next() {}` on separate `\n` lines inside/after the multiline `${(() => { ... })()}` template.
    3. `analyze_tool_description_mentions_repo_map`.
  - In `crates/mehh-tools/src/apply_patch/tool.rs`: `apply_patch_parameters_requires_patch`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-tools --lib js_template_literal_with` ; `cargo test -p mehh-tools --lib apply_patch_parameters_requires_patch`
  - Expected: FAIL.
- [ ] **Step 3: Implement full-interpolation masking, single-pass `track_brace_end`, schema polish, and shared `LineSpan`**
  - In `analyze.rs::mask_non_code_lines`: whenever `!template_brace_depths.is_empty()`, only replace the character emitted to `out` with `' '` — **never** short-circuit before the `//`, `/*`, quote, `{`, and `}` state-machine branches (otherwise comments like ``${ foo() // }\n}`` close template depth prematurely). Rewrite `track_brace_end` to scan `masked_lines[start_idx..]` in a single lightweight pass, remove the now-unused `lines: &[&str]` parameter and update all 3 call sites (`L661, 698, 738`). Add `'repo_map'` to `AnalyzeTool::description()`.
  - In `apply_patch/tool.rs:988-998`: add `"required": ["patch"]`.
  - Move `LineSpan` / `split_lines_with_offsets` into `core/text.rs`, delete the copies in `apply_patch/matcher.rs` and `edit.rs`, keep `fn find_fuzzy_matches(content: &str, old_norm: &str)` delegating to `fn find_fuzzy_matches_in_lines(content_lines: &[LineSpan<'_>], old_norm: &str)` (preserving `edit.rs:421` and 6 unit tests at `L1352-1364`), and lazily compute `content_lines` once via `Option<Vec<LineSpan<'_>>>` outside the `for edit in edits` loop in `edit.rs`.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-tools --lib analyze::tests` ; `cargo test -p mehh-tools --lib edit::tests` ; `cargo test -p mehh-tools --lib apply_patch`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-tools/src/analyze.rs crates/mehh-tools/src/apply_patch/ crates/mehh-tools/src/edit.rs crates/mehh-tools/src/core/text.rs`
  - `git commit -m "fix(tools): fix JS/TS template interpolation in analyze, share LineSpan, and polish schemas"`

---

### Task 7: Fix `web/output.rs` `matched_query`, Deduplicate `web_fetch` Policy Checks & 3xx Redirect Driver (`P1-2`, `P2-7`, `Dup #5`, `Dup #6`)

**Files:**
- Modify: `crates/mehh-tools/src/web/output.rs:216-237`
- Modify: `crates/mehh-tools/src/lib.rs:261-282`
- Modify: `crates/mehh-tools/src/web/fetch_tool.rs:249-251, 451-524`
- Modify: `crates/mehh-tools/src/web/html_markdown.rs:653-671`
- Modify: `crates/mehh-tools/src/web/native/html_parse.rs:278-296`
- Modify: `crates/mehh-tools/src/web/native/enrich.rs:160-203`
- Modify: `crates/mehh-tools/src/web/native/sources.rs:254-342`
- Modify: `crates/mehh-tools/src/web/mod.rs` (shared redirect helper)

- [ ] **Step 1: Write failing tests**
  - In `web/output.rs`: `format_fetch_content_with_intent_falls_back_when_matched_query_is_false` — 12K char page with non-matching `intent` returns inline `format_fetch_content` without spilling or mislabeling `[Intent-filtered passages ...]`.
  - In `web/fetch_tool.rs`: verify `SandboxUrlPolicyChecker` + `WebFetchTool` checks initial URL once (not 3x) while keeping `direct_with_sandbox_config_blocks_3xx_redirect_to_denied_domain` passing.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-tools --lib format_fetch_content_with_intent_falls_back`
  - Expected: FAIL.
- [ ] **Step 3: Implement `matched_query` gate, policy dedup, `is_void_tag` & shared 3xx redirect driver**
  - Gate `web/output.rs:216` with `.filter(|p| p.matched_query)`.
  - Remove the redundant `WebFetchTool::execute` pre-check (`L249-251`, already enforced by `check_local_hop_policy` before I/O) and in `lib.rs:277-279` skip `.with_sandbox_config` on `WebFetchTool` when `SandboxUrlPolicyChecker` wraps `web.url_policy_checker` (keep `.with_sandbox_config` on `WebSearchTool` and keep `check_local_hop_policy` intact for direct callers).
  - Make `html_markdown::is_void_tag` `pub(crate)` and delete `html_parse::is_html_void_tag`.
  - Extract a shared manual 3xx redirect driver in `web/mod.rs` using a typed `enum RedirectLoopError { Cancelled, Transport(ProviderError), TooManyRedirects { status: u16 }, MissingLocation { status: u16, url: Url }, InvalidRedirectUrl(String), HostPolicyBlocked(String), UrlPolicyBlocked(String) }`, caller-supplied `max_redirects` (`10` vs `3`), request-builder closure `FnMut(usize, &Url) -> RequestBuilder`, optional per-response observer `FnMut(&reqwest::Response)` (for `remote_addr()` downgrade on 3xx hops), and async hop policy hook — keeping hop-0 validation in callers so `sources.rs` cooldown isolation (`PolicyBlocked` = no cooldown) and `fetch_tool.rs` CF-retry `Transient` fallback stay intact.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-tools --lib web::`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-tools/src/lib.rs crates/mehh-tools/src/web/`
  - `git commit -m "fix(web): respect matched_query, dedup fetch policy checks, void tags, and 3xx redirect loop"`

---

### Task 8: Optimize `find.rs`, `grep.rs`, `undo_edit.rs` & Unify `WorkspaceFileIndex` Fallback (`Dead #1`, `Dead #2`, `HotPath #3`, `HotPath #4`, `HotPath #5`, `Dup #7`)

**Files:**
- Modify: `crates/mehh-tools/src/core/index.rs`
- Modify: `crates/mehh-tools/src/find.rs:149-307`
- Modify: `crates/mehh-tools/src/analyze.rs:787-840`
- Modify: `crates/mehh-tools/src/grep.rs:150-220, 545-640`
- Modify: `crates/mehh-tools/src/undo_edit.rs:335-425, 906-934`

- [ ] **Step 1: Write failing / regression tests**
  - In `undo_edit.rs`: `evict_for_budget_with_shared_tx_snapshots_evicts_only_until_under_budget` (Review Focus #5: shared `Arc<[u8]>` tx snapshots stop evicting once `total_bytes + incoming <= MAX_TOTAL_UNDO_BYTES`, never wiping remaining valid snapshots).
  - In `find.rs`: `find_matches_unicode_and_slash_patterns_with_file_name_start`.
- [ ] **Step 2: Run tests to verify baseline**
  - Run: `cargo test -p mehh-tools --lib undo_edit::tests` ; `cargo test -p mehh-tools --lib find::tests`
- [ ] **Step 3: Implement dead-code cleanup, index sharing, SIMD literal grep & `undo_edit` optimizations**
  - Extract `WorkspaceFileIndex` + `WalkBuilder` fallback into `core/index.rs` (aligning `analyze.rs:831` with `hidden(false)` + `depth() == 0` guard), remove dead `pattern_str.contains('\\')` and duplicate `file_name` checks in `find.rs`, slice `&entry.rel_path[entry.file_name_start..]` (never `&rel_str[entry.file_name_start..]`, which panics on subdirectory searches), and slice `&entry.rel_lower[pfx_len..]` only when `pat_is_ascii` (falling back to Unicode `rel_str.to_lowercase()` otherwise).
  - In `grep.rs`: remove unreachable `(probe_len as u64) > GREP_MAX_FILE_BYTES` and duplicate `is_known_binary_extension` in `scan_one`, switch `is_known_binary_extension` to `eq_ignore_ascii_case`, and compile `bytes_prefilter: Option<regex::bytes::Regex>` **only** when `is_plain_literal` using `RegexBuilder::new(&regex::escape(pattern)).case_insensitive(ignore_case)` with default `unicode(true)` (preserving non-ASCII `ignoreCase` & avoiding line-anchor false negatives, without adding `memchr` to `Cargo.toml`).
  - In `undo_edit.rs`: deduplicate `lock_paths` by `PathBuf` equality before validation/locking; have `detach_tx_from_snapshots` & `remove_tx_by_id` return `bool` (`bytes_changed`, keeping `if bytes_changed { self.recompute_total_bytes(); }` in `detach_tx_from_snapshots` so `L3131-3135` passes), and in `evict_for_budget` (`L414-416`) call `self.recompute_total_bytes()` only when `!self.remove_tx_by_id(old_tid, false)` (eliminating double recompute while keeping `self.total_bytes` accurate per iteration).
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-tools --lib find::tests` ; `cargo test -p mehh-tools --lib grep::tests` ; `cargo test -p mehh-tools --lib undo_edit::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-tools/src/core/index.rs crates/mehh-tools/src/find.rs crates/mehh-tools/src/analyze.rs crates/mehh-tools/src/grep.rs crates/mehh-tools/src/undo_edit.rs`
  - `git commit -m "perf(tools): optimize find/grep/undo_edit hot paths and share WorkspaceFileIndex fallback"`

---

### Task 9: Fix `mehh-mcp` Response Drops, Image MIME Normalization, Transport Dedup & `mehh-tui` Theme (`P1-5`, `P1-6`, `P2-8`, `Dead #4`, `Dup #9` MCP)

**Files:**
- Modify: `crates/mehh-mcp/src/client.rs:238-243, 350-490`
- Modify: `crates/mehh-mcp/src/tool_adapter.rs:160-166, 606-635, 1374-1435`
- Modify: `crates/mehh-mcp/src/transport.rs:306-393, 649-663`
- Modify: `crates/mehh-tui/src/theme.rs:517-540, 794-808`

- [ ] **Step 1: Write failing tests**
  - In `mehh-mcp/src/client.rs`: `enqueue_response_full_channel_does_not_block_reader_and_caps_fallback` (Review Focus #4: full `writer_tx` does not stall `reader_handle`, uses bounded/permit-capped async fallback with timeout or surfaces error on sustained saturation).
  - In `mehh-mcp/src/tool_adapter.rs`: `convert_mcp_result_normalizes_uppercase_and_parameterized_image_mime_in_image_and_resource_blocks` (`"IMAGE/PNG"` and `"image/png; charset=binary"` normalize to `"image/png"` in both `McpContentBlock::Image` and `McpContentBlock::Resource`).
  - In `mehh-tui/src/theme.rs`: `theme_fg_respects_color_profile_none_even_with_non_empty_code` (construct `Theme::dark().with_color_profile(ColorProfile::None)` directly with no env mutation).
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-mcp --lib enqueue_response` ; `cargo test -p mehh-mcp --lib convert_mcp_result_normalizes` ; `cargo test -p mehh-tui --lib theme_fg_respects_color_profile_none`
  - Expected: FAIL.
- [ ] **Step 3: Implement `mehh-mcp` and `mehh-tui` fixes**
  - In `client.rs::enqueue_response`: keep `reader_handle` non-blocking; on `TrySendError::Full(msg)`, dispatch via a permit-bounded async fallback sender with parameterized timeout (`enqueue_response_with_timeout`), gating `notify_error_listeners` on `!closed.load(Ordering::SeqCst)` (avoiding shutdown noise) and dropping `lock_std(&error_listeners)` before invoking callbacks.
  - In `tool_adapter.rs`: extract `normalize_mime_base(mime: &str) -> String` and use it across all 5 sites (`is_text_mime_type`, `McpContentBlock::Image`, `McpContentBlock::Resource`, and both `ReadMcpResourceTool` sites).
  - In `transport.rs`: clean `spawn_env_owned` (`L649-663`) and extract `#[cfg(windows)] enum WindowsStdioSpec` shared by `build_stdio_command` and `build_windows_raw_stdio_cmdline`.
  - In `theme.rs`: add private `Theme::load_raw(name)` so `Theme::load_for_terminal` calls `ColorProfile::from_env()` and downsamples once; in `Theme::fg`, return `text.to_string()` when `self.color_profile == ColorProfile::None || color_code.is_empty()` and append `self.reset()`.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-mcp --lib` ; `cargo test -p mehh-tui --lib theme::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-mcp/src/client.rs crates/mehh-mcp/src/tool_adapter.rs crates/mehh-mcp/src/transport.rs crates/mehh-tui/src/theme.rs`
  - `git commit -m "fix(mcp,tui): bound enqueue_response fallback, normalize image MIME, dedup transport, and fix Theme::fg"`

---

### Task 10: Fix Post-Edit Checks, Subagent `Blocked`/Tokens, Approval Preview & Audit Redaction Count (`BUG-09`, `BUG-10`, `BUG-13`, `BUG-14`, `BUG-21`, R1 `Dup #2`)

**Files:**
- Modify: `crates/mehh-coding-agent/src/post_edit_check.rs:103, 127-157, 280, 485-530, 635, 740-753, 856-965, 1079-1535`
- Modify: `crates/mehh-coding-agent/src/subagent/runner.rs:130-145, 835-844`
- Modify: `crates/mehh-coding-agent/src/audit.rs:224-236, 512-667, 991-1005, 1178-1366`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:32-213`
- Modify: `crates/mehh-coding-agent/src/interactive/tests.rs:7488-7502`
- Modify: `crates/mehh-coding-agent/src/tool_inspection.rs:2005-2088`

- [ ] **Step 1: Write failing tests**
  - In `post_edit_check.rs`:
    1. `delete_only_apply_patch_at_end_of_batch_still_runs_level1_for_earlier_edits`.
    2. `balanced_delimiters_handles_go_raw_strings_cpp_raw_and_digit_seps_and_java_text_blocks`.
  - In `subagent/runner.rs`: `blocked_tool_emits_subagent_blocked_event_and_status_line_includes_cached_tokens`.
  - In `tool_inspection.rs` / `tests/test_tool_inspection.rs`: `memory_skill_approval_request_includes_preview_in_approve_and_smart_approve`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib delete_only_apply_patch_at_end_of_batch` ; `cargo test -p mehh-coding-agent --lib memory_skill_approval_request_includes_preview`
  - Expected: FAIL.
- [ ] **Step 3: Implement post-edit, subagent, unified arg summary, and audit fixes**
  - In `post_edit_check.rs`: when `is_last && current_paths.is_empty()`, still flush `turn_modified` and run `check_level1_batch` on prior succeeded edits; change `run_sandboxed_toolchain_check` (`L740-753`) to return a 3-state enum (`Passed | Failed(String) | NotFound`), check `inspector.is_command_denied_by_rules("python3 -I", cwd)` before falling back `"python"` -> `"python3"` (handling exit `127` + `NotFound`, updating `level1_precheck_allowed`); refactor `check_balanced_delimiters` (`L280, 635`) to take a `DelimiterLang` enum (updating 6 unit test calls at `L1079, 1083, 1087, 1090, 1530, 1535`) supporting Go `` `...` `` (without `\` or `${...}`), C++ `R"delim(...)delim"` + `1'000` digit separators, and Java `"""..."""`.
  - In `subagent/runner.rs`: emit sanitized `SubagentEventKind::Blocked` in `wire_child_hooks` when `res.block` is true, and sum `input + cache_read + cache_write` in `ChildOutcome::status_line`.
  - Unify arg summarization in `audit.rs` (`pub fn summarize_tool_args(args)` wrapping `pub(crate) fn summarize_tool_args_for_tool_with_count(tool_name: Option<&str>, args: &Map<String, Value>, compact_ui: bool) -> (String, usize)`) so both `audit.rs:1178, 1189, 1366` and `interactive/tests.rs:7488-7502` contracts pass (covering `undo_edit`, `call_deferred_tool`, `tasks`, `apply_patch` via `parse_patch`, `memory_skill`, and secret redaction; note `anti_drift_guardrails.rs:627` forbids duplicating `"bash" | "powershell"` classification outside `audit.rs`), and wire it into both `Approve` and `SmartApprove` fallback arms of `PermissionInspector` (`tool_inspection.rs:2005-2088`, returning `(!summary.is_empty()).then_some(summary)`).
  - Increment `entry.secrets_redacted` (before pushing/writing JSONL) in addition to `guard.redaction_count` with `.1` in `SecurityAuditLog::record` (`audit.rs:224-236`), and update `audit_log_records_redacts_secrets_and_reads_jsonl` (`audit.rs:991-1005`) expected `redaction_count` (`2 -> 3`).
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib post_edit_check::tests` ; `cargo test -p mehh-coding-agent --lib subagent::` ; `cargo test -p mehh-coding-agent --lib audit::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/src/post_edit_check.rs crates/mehh-coding-agent/src/subagent/runner.rs crates/mehh-coding-agent/src/audit.rs crates/mehh-coding-agent/src/interactive/events/signals.rs crates/mehh-coding-agent/src/tool_inspection.rs`
  - `git commit -m "fix(agent): fix post-edit batch/delimiters, subagent blocked/tokens, memory_skill preview, and audit count"`

---

### Task 11: Make `new_session` Lazy, Fix `session_search` Truncation + BM25 Cache & Offload Sync Slash I/O (`BUG-16` part B, `BUG-17`, `BUG-22`, R1 Sec 4A.1)

**Files:**
- Modify: `crates/mehh-coding-agent/src/session/mod.rs:140` (`set_session_name_async`)
- Modify: `crates/mehh-coding-agent/src/session/storage.rs:142-176, 570-604, 1291-1333`
- Modify: `crates/mehh-coding-agent/src/agent_session/mod.rs:1858-2117` (`load_reload_inputs` + `apply_prepared_reload` + `reload_async`)
- Modify: `crates/mehh-coding-agent/src/session_search.rs:19, 220-355, 425-570, 1214-1274`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/mod.rs:453-531, 855, 1353, 1371, 1403, 1428, 1453, 1639, 1727-1732, 1884, 1908`
- Modify: `crates/mehh-coding-agent/src/interactive/events/input.rs:995`
- Modify: `crates/mehh-coding-agent/src/interactive/tests.rs:12838`

- [ ] **Step 1: Write failing tests**
  - In `session/tests.rs`: `new_session_defers_file_creation_until_first_persisted_entry`.
  - In `session_search.rs`: `browse_and_read_resolve_sessions_older_than_top_64_and_cache_bm25_by_mtime`.
- [ ] **Step 2: Run tests to verify they fail**
  - Run: `cargo test -p mehh-coding-agent --lib new_session_defers_file_creation` ; `cargo test -p mehh-coding-agent --lib browse_and_read_resolve_sessions_older_than_top_64`
  - Expected: FAIL.
- [ ] **Step 3: Implement lazy `new_session`, `session_search` caching/unbounded lookup, and `spawn_blocking` slash commands**
  - In `session/storage.rs::new_session`: set `self.file_path = Some(new_path); self.header_persisted = false;` instead of eagerly calling `write_file_atomic`. Unify the 3 safe `.jsonl` dir scanners (`list_sessions_in_dir`, `latest_session_path_in_dir`, `session_search::list_safe_session_files`), preserving `session_search.rs:237` returning `Err("Refusing to read symlinked session directory")` while `storage.rs` returns `Ok(Vec::new())` / `Ok(None)`.
  - In `session_search.rs`: separate untruncated safe file listing (for `execute_browse` `total` and `resolve_safe_session` in `execute_read`/`execute_search`) from the 64-file cap for full-corpus search; avoid double-opening files and add a bounded `Arc<std::sync::Mutex<SessionSearchCache>>` on `SessionSearchTool` (locked strictly for lookup/insert and released during file I/O) caching parsed records + `Bm25Index` by `(path, mtime, len)`; update `session_search.rs:1214-1274` if `SafeSessionFile` gains `len: u64`.
  - In `agent_session/mod.rs` + `session/mod.rs` + `interactive/commands/mod.rs`: `/new` becomes zero-I/O once `new_session` is lazy (no `spawn_blocking` needed); split `AgentSession::reload()` (`mod.rs:1858-2117`) into `load_reload_inputs` + `apply_prepared_reload` + `reload_async()`, add `SessionManager::set_session_name_async` (`session/mod.rs:140`), offload `Theme::load_for_terminal` (`commands/mod.rs:1731`), and use `prepare -> tokio::task::spawn_blocking -> commit` for `/fork`, `/clone`, `/sessions`, `/resume`, `/name`, `/reload`, `/export`, and `/import`. Make `open_session_switcher` `async fn` and `.await` it at all 3 sites (`commands/mod.rs:1453`, `input.rs:995`, `interactive/tests.rs:12838`), keeping sync `list_session_candidates` for `autocomplete.rs:530`.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib session::tests` ; `cargo test -p mehh-coding-agent --lib session_search::tests` ; `cargo test -p mehh-coding-agent --lib interactive::tests`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/src/session/ crates/mehh-coding-agent/src/agent_session/mod.rs crates/mehh-coding-agent/src/session_search.rs crates/mehh-coding-agent/src/interactive/`
  - `git commit -m "perf(session): lazy new_session, unbounded session_search lookup + BM25 cache, async slash I/O"`

---

### Task 12: Cross-Crate Layer-0-Compliant Deduplication (`Dup #3`, `Dup #4`, `Dup #8`, `Dup #9` shell)

**Files:**
- Modify: `crates/mehh-ai/src/unicode.rs`, `crates/mehh-ai/src/oauth.rs:922`, `crates/mehh-ai/src/lib.rs`
- Modify: `.agents/wiring_manifest.json:3-8` (`legacy_verbatim_strip_files`)
- Modify: `crates/mehh-sandbox/src/prepare.rs:601-616`
- Modify: `crates/mehh-mcp/src/tool_adapter.rs:186-287, 510-532`
- Modify: `crates/mehh-mcp/src/config.rs:228-259, 312-381`
- Modify: `crates/mehh-tools/src/core/output.rs:4-23`, `crates/mehh-tools/src/core/shell.rs:65-205, 1329-1886`, `crates/mehh-tools/src/core/context.rs:13-76`, `crates/mehh-tools/src/grep.rs:40-48`, `crates/mehh-tools/src/web/output.rs:283-299`, `crates/mehh-tools/src/web/native/rank.rs:674-686`
- Modify: `crates/mehh-coding-agent/src/lib.rs:75-110`, `crates/mehh-coding-agent/src/agent_session/compaction.rs:23-49`

- [ ] **Step 1: Write parity tests**
  - In `crates/mehh-ai/src/unicode.rs`: test shared UTF-8 floor/head/tail/middle truncation (using `\u{1F600}` escapes or BMP chars like `"界"`/`"é"`, never literal supplementary emojis `U+1F300..=U+1FAFF`), union `strip_ansi_control_and_bidi(raw, preserve_newlines_tabs, preserve_cr)` (covering 3-char charset `\x1b(B`, C0/DEL/C1/bidi, bounded 1024 OSC, and `\r` preservation), and `resolve_home_dir_with` via closure injection (never raw `std::env::set_var` without `*_LOCK`).
  - In `crates/mehh-tools/src/core/shell.rs`: verify `clean_terminal_output` bounds unterminated OSC to `MAX_ESCAPE_SEQ_CHARS` and strips C0/DEL/C1/bidi (without fast-path bypass) while preserving `\r` progress collapse (`cache_opt_clean_terminal_output_strips_ansi_and_collapses_progress_cr` and `part2_shell_clean_utf8_timeout_and_exit_suffix_fixes`).
- [ ] **Step 2: Run tests to verify baseline**
  - Run: `cargo test -p mehh-ai --lib unicode::tests` ; `cargo test -p mehh-mcp --lib tool_adapter::tests`
- [ ] **Step 3: Consolidate shared helpers without violating Layer 0/Layer 2 boundaries**
  - Add UTF-8 truncation helpers, union `strip_ansi_control_and_bidi(raw: &str, preserve_newlines_tabs: bool, preserve_cr: bool)` (handling 3-char charset designators `(`/`|`/`*`/`+` before 2-byte ESC fallback), `user_home_dir` + `resolve_home_dir_with`, and parameterized 40-hop symlink component resolver (`fail_closed` vs `lossy` + optional verbatim strip) to `mehh-ai` — keeping non-lowercasing `pub fn strip_win_verbatim_path(path: &Path) -> PathBuf` inside `crates/mehh-ai/src/oauth.rs` (auto-re-exported via `pub use oauth::*;`, called by both `normalize_lock_path` and `mehh-mcp/src/config.rs`) so `production_verbatim_prefix_strip_ratchet` never sees a new unauthorized file, and removing `crates/mehh-mcp/src/config.rs` from `legacy_verbatim_strip_files` in `.agents/wiring_manifest.json` in the same commit; keep `mehh-tui` completely independent (zero `mehh-*` deps).
  - Migrate `mehh-mcp`, `mehh-tools`, and `mehh-coding-agent` callers to `mehh-ai` helpers (preserving `pub use mehh_ai::{floor_char_boundary, truncate_head};` in `core/output.rs` and `pub(crate) use mehh_ai::user_home_dir;` in `mehh-coding-agent/src/lib.rs`); update `clean_terminal_output`'s fast path (`shell.rs:66`) to scan for any byte `< 0x20` (other than `\n`/`\t`), `0x7f`, or non-ASCII C1/bidi before returning `Cow::Borrowed`, pass `(true, true)` to `strip_ansi_control_and_bidi`, and normalize `\r\n` -> `\n` (or `strip_suffix('\r')` per line) **before** running `rsplit('\r')` so normal CRLF lines do not enter the progress-bar collapse branch; align `mehh-sandbox::prepare::home_dir` locally with `HOMEDRIVE`+`HOMEPATH` and whitespace trimming.
  - Extract the ~180-line shared subprocess streaming/`tokio::select!`/outcome driver in `mehh-tools/src/core/shell.rs` using a `SelectAction` break pattern (returning `Cancel`/`Timeout`/`GraceExpired` from `select!` before calling `terminate().await`) and keeping `ExitStatusExt` / `WindowsSandboxedChildGuard` / 500ms thread-join helpers behind `#[cfg(windows)]`.
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-ai --lib` ; `cargo test -p mehh-sandbox --lib` ; `cargo test -p mehh-mcp --lib` ; `cargo test -p mehh-tools --lib` ; `cargo test -p mehh-cli --test anti_drift_guardrails`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-ai/ crates/mehh-sandbox/src/prepare.rs crates/mehh-mcp/src/ crates/mehh-tools/src/ crates/mehh-coding-agent/src/ .agents/wiring_manifest.json`
  - `git commit -m "refactor: unify UTF-8 truncation, ANSI/bidi sanitizer, home_dir, symlink resolver, and shell driver"`

---

### Task 13: Deduplicate `file_lock.rs`, Path Normalization, `SettingSpec` Table & Clean Dead Code (R1 `Dup #1`, `Dup #3`, `Dup #6`, `BUG-23`, Dead Code)

**Files:**
- Create: `crates/mehh-coding-agent/src/file_lock.rs`
- Modify: `crates/mehh-coding-agent/src/lib.rs`, `models_config.rs`, `permissions.rs`, `session/storage.rs`, `settings.rs`, `trust.rs:638-654`, `auth.rs:408-497`
- Modify: `crates/mehh-coding-agent/src/system_prompt.rs:20-38`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/settings_ui.rs:7-73, 542-1463`, `autocomplete.rs`, `mod.rs:53, 468-531, 1283-1286`, `events/mod.rs:1873`, `state.rs:1085`, `interactive/tests.rs:1860`
- Modify: `crates/mehh-cli/src/bootstrap.rs:26, 407, 638-1386`
- Modify: `crates/mehh-cli/tests/anti_drift_guardrails.rs:2660-2776`

- [ ] **Step 1: Write tests for `file_lock` and `SettingSpec` parity**
  - `file_lock::tests::bounded_lock_wait_evicts_idle_entries_past_128_cap_and_private_dir_0o700` (migrating `trust_locks_evict_idle_entries_past_128_cap` from `trust.rs:638-654`).
  - `settings_ui::tests::setting_spec_table_covers_all_15_keys_aliases_and_7_thinking_levels` (verifies `"auto-verify"` alias works, `copy_toggle` keeps `"default_provider"`/`"default_model"`, and thinking descriptions list all 7 levels `off / minimal / low / medium / high / xhigh / max`, including `autocomplete.rs:51-56` fallback).
- [ ] **Step 2: Run tests to verify baseline**
  - Run: `cargo test -p mehh-coding-agent --lib trust_locks_evict`
- [ ] **Step 3: Implement `file_lock.rs`, `SETTING_SPECS`, path-key dedup, and dead-code removal**
  - Create `file_lock.rs` using `mehh_ai::oauth::create_private_dir_all` (`0o700` on Unix), `try_lock()` polling (`15ms` interval, `30s` default timeout), and RAII `Drop` `file.unlock()` released **before** `_in_proc_guard` drops; migrate all 5 sync lock registries + `settings_ui.rs:73` (`with_settings_file_lock`) + `auth.rs::acquire_auth_file_lock` (updating `auth.rs:434-435, 471-472` doc comments), and remove `TRUST_LOCKS` test from `trust.rs`.
  - Deduplicate `format_lexical_project_key` (`system_prompt.rs`) & `normalize_project_key` (`trust.rs`); keep `settings.rs::strip_windows_verbatim_prefix` intact.
  - Pair an exhaustive `enum SettingId` with `pub(super) const SETTING_SPECS: &[SettingSpec]` (15 entries) replacing the 7 parallel settings `match` blocks in `settings_ui.rs` & `autocomplete.rs` (keeping `"default_provider"` & `"default_model"` in `copy_toggle` per `wiring_contracts.rs:631-656`, fixing the unreachable `"auto-verify"` arm at `settings_ui.rs:1216` and `BUG-23` 7-level thinking copy across `commands/mod.rs:53`, `autocomplete.rs:149`, and `autocomplete.rs:51-56`). Update `interactive_slash_commands_and_settings_keys_stay_in_lockstep` in `crates/mehh-cli/tests/anti_drift_guardrails.rs:2660-2776` to validate `SETTING_SPECS` (`>= 10` unique keys) and exhaustive `SettingId` dispatch.
  - Remove dead `match Ok::<Vec<_>, anyhow::Error>` in `open_session_switcher` (`commands/mod.rs:468-531`, coordinating with Task 11), dead `summarize` field on `StartTreeNavigate` (`state.rs:1085` + `events/mod.rs:1873` + `interactive/tests.rs:1860`), and unused `_cli_mode` in `bootstrap.rs::resolve_trust_and_settings` (updating callers/tests at `L638-1386`).
- [ ] **Step 4: Run tests to verify they pass**
  - Run: `cargo test -p mehh-coding-agent --lib` ; `cargo test -p mehh-cli --bin mehh` ; `cargo test -p mehh-cli --test wiring_contracts` ; `cargo test -p mehh-cli --test anti_drift_guardrails`
  - Expected: PASS.
- [ ] **Step 5: Commit**
  - `git add crates/mehh-coding-agent/ crates/mehh-cli/src/bootstrap.rs crates/mehh-cli/tests/anti_drift_guardrails.rs`
  - `git commit -m "refactor(agent): unify file_lock, SettingSpec table, path-key helpers, and remove dead code"`

---

### Task 14: Targeted Clippy, Tests & Workspace/Anti-Drift Guardrails Verification

**Files:**
- Verify only (no source edits unless fixing a guardrail failure).

- [ ] **Step 1: Run Clippy on every touched crate**
  - Run (PowerShell 5.1): `cargo clippy --no-deps -p mehh-ai ; cargo clippy --no-deps -p mehh-sandbox ; cargo clippy --no-deps -p mehh-tui ; cargo clippy --no-deps -p mehh-mcp ; cargo clippy --no-deps -p mehh-tools ; cargo clippy --no-deps -p mehh-coding-agent ; cargo clippy --no-deps -p mehh-cli --bin mehh`
  - Expected: 0 warnings / 0 errors.
- [ ] **Step 2: Run unit & integration tests on touched crates**
  - Run: `cargo test -p mehh-ai --lib ; cargo test -p mehh-sandbox --lib ; cargo test -p mehh-tui --lib ; cargo test -p mehh-mcp --lib ; cargo test -p mehh-tools --lib ; cargo test -p mehh-tools --test test_analyze --test test_undo_edit --test test_regressions --test cross_crate_security_parity ; cargo test -p mehh-coding-agent --lib ; cargo test -p mehh-coding-agent --test test_bm25_tool_search --test test_tool_inspection --test test_agent_session_governance ; cargo test -p mehh-cli --lib ; cargo test -p mehh-cli --bin mehh ; cargo test -p mehh-cli --test wiring_contracts`
  - Expected: PASS.
- [ ] **Step 3: Run `workspace_guardrails.rs` and `anti_drift_guardrails.rs`**
  - Run `cargo test -p mehh-cli --test workspace_guardrails ; cargo test -p mehh-cli --test anti_drift_guardrails` (if `mehh.exe` is locked by a running session on Windows, use `--target-dir "$env:TEMP\mehh-verify"` and remove after; standalone `rustc --edition 2021 --test` + `$env:CARGO_MANIFEST_DIR` applies **only** to `workspace_guardrails.rs` since `anti_drift_guardrails.rs` depends on `serde_json`).
  - Expected: PASS (`allowed_crate_layers`, `legacy_verbatim_strip_files`, `sibling_families`, `tracked_registries` all green).
