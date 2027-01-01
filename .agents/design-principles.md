# Design Principles

Durable trade-off principles distilled from the last 100 non-merge commits in this repository (total non-merge commits: 261; mined range: `19c3f76`..`871f04d`, 2026-12-16 to 2026-12-28).
Use these when choosing between two plausible designs before asking the user. Record any maintainer override in the **Corrections Log** below.

---

## 1. One canonical path in-tree; delete superseded stacks and test-only branches

- **What it says NO to:**
  - Keeping a legacy backend or fallback stack behind a flag "just in case" after its replacement lands.
  - Carrying unused upstream modules, crates, or stubbed schedulers in-tree.
  - Leaving `#[cfg(test)]` or boolean-switched alternate paths (e.g., automatic redirects) inside production helpers.
  - Copy-pasting a second rule evaluator, restore loop, or lookup instead of sharing the single winning implementation.
- **Proof commits:**
  - `5195bf4` `feat(mehh-search): trimmed rebranded Mehhsearch core in-tree; remove vendor copy` — dropped unused upstream crates (`askama`, `tantivy`, `rmcp`, db-engines), web/MCP/crawler/diagnostics modules, and the vendor copy; trimmed to 35 configs over 24 engine files.
  - `d62624f` `refactor(tools): remove legacy web providers and remote extract; Mehhsearch is the backend` — deleted `mcp_rpc.rs`, `providers.rs`, `router.rs`, and `native/*` (`+784 / -11,160` lines).
  - `759828f` `refactor(fetch): retire test-only automatic redirects` — removed `public_client_with_redirects` and `automatic_redirects: bool` so production and tests share `Policy::none()`.
  - `d09b900` `refactor(search): remove unreachable embedded index scheduling` — removed 320 lines of unreachable scheduling code.
  - `ffab294` `refactor(permissions): reuse winning rule evaluation` — consolidated duplicate evaluation logic onto one helper.
  - `871f04d` `chore: snapshot workspace changes and remove dead code in mehh-search/mehh-tui` — removed verified dead code rather than leaving dormant stubs.
- **Sample decision:** *"Should we keep the old remote extract/search provider behind a `--legacy-web` flag in case Mehhsearch misses a result?"* → **No.** Fix Mehhsearch directly; do not maintain a parallel fallback stack.

## 2. Freeze, intersect, and cap authority — never widen or reset it implicitly

- **What it says NO to:**
  - Letting child subagents run with broader tool authority than their parent's active policy.
  - Letting a config reload overwrite an explicit CLI override (e.g., `--harness-profile`) or loosen base sandbox policy.
  - Reading unbounded files or accepting unbounded empty revisions before checking a budget cap.
  - Treating "no restrictive rule configured" and "restrictive rule configured" identically in Auto mode (when no restrictive shell rule exists, Auto mode may allow unparseable shell; when any restrictive rule exists, it still blocks).
  - Retrying non-retryable TLS/SSRF policy rejections via generic `is_connect()` checks, or honoring `Retry-After: 0` verbatim without a floor/ceiling clamp.
- **Tie-breaker (explicit session scope vs. global baseline):**
  - This principle forbids *implicit*, *untrusted*, and *parent→child* widening — not *explicit* user choices inside a trusted session.
  - On reload, apply the reload ratchet to the **base config before** layering explicit `session_sandbox_overrides` (when `!trusted || no_approve`, skip session overrides entirely).
  - On equal-specificity permission ties (outside hard denies), an **explicit session rule** beats a **global** rule (`>=`).
- **Proof commits:**
  - `1f68ac8` `fix(subagent): intersect child policy with inherited tool authority` — threads `harness_profile` and `deferred_catalog` so child policy intersects rather than widens.
  - `85749cb` `feat(cli): preserve explicit harness profile across reloads` — explicit `--harness-profile` survives reloads instead of reverting to defaults.
  - `099175f` `fix(policy): apply reload ratchet before session overrides, fix session rule precedence and profile clamp` — ratchet clamps base config before explicit session overrides; equal-specificity session rule beats global `AskBefore`.
  - `e226f95` `feat(agent): freeze session policy and refresh turn verification safely` — freezes resolved session policy instead of mutating it implicitly mid-session.
  - `665fbc3` `fix(undo): bound transaction disk snapshots before mutation` — enforces `MAX_TX_DISK_BYTES` (16 MiB) via `SnapshotBudget` before mutating files.
  - `a1b611e` `fix(undo): bound empty revisions and invalidate stale approvals` — caps empty revisions and invalidates stale approvals instead of carrying them forward.
  - `6547a55` `fix(permissions): allow unparseable shell in Auto mode without restrictive rules` — boundary nuance: relaxes *only* when `has_restrictive_shell_rule` is false.
  - `19ef302` `fix(ai): check non-retryable TLS/SSRF errors before is_connect and clamp Retry-After floor` — fails fast on policy errors before `is_connect()` and clamps `Retry-After` to `250ms`–`60s` instead of dropping the header.
- **Sample decision:** *"When a user reloads settings mid-session, should we drop the CLI `--harness-profile` and let spawned subagents inherit the model's full default toolset?"* → **No.** Keep explicit CLI/session overrides frozen and intersect child tool authority with the parent's policy.

## 3. Pin contracts and measure before splitting or optimizing

- **What it says NO to:**
  - Mixing structural module splits with behavior changes in the same step.
  - Landing speculative performance tweaks or cleanups without a deterministic baseline or holdout gate.
  - Retiring or rearranging subtle logic (permissions, undo diff, redirect hops) without first pinning its contract with tests.
- **Proof commits:**
  - `2dcb23a` `test(permissions): pin evaluation matrix before split` — added 321 lines of matrix tests directly before `ffab294` and the `190a706`/`e0e0f8e`/`1c3b93c` splits.
  - `762630e` `test(undo): pin diff inputs before split` — pinned diff inputs directly before `e113c52`/`d381931`/`2bb97e2`/`1e0381b`.
  - `c6d5b0d` `test(fetch): pin manual redirect hops` — pinned manual redirect behavior before `759828f` retired automatic redirects.
  - `b4d9068` `test: establish deterministic cleanup measurements` — locked measurements before cleanup refactors.
  - `6d39c1f` `feat(bench): pin paired evaluation runner and guardrails (Baseline-A blocked)` and `68c4796` `test(bench): add 3-final holdout gate, Stage 4 profile baseline, and harness hardening` — required holdout gates and baselines before accepting harness/profile changes.
- **Sample decision:** *"Should we split `agent_session/mod.rs` and tweak compaction thresholds in the same commit to save time?"* → **No.** Pin the current contract with tests first, land pure moves separately, and evaluate threshold changes against a baseline.

## 4. Pay only for work and context the current turn actually needs

- **What it says NO to:**
  - Injecting verbose guided rules or proactive compaction overhead into every profile by default.
  - Rescanning full message history, copying empty histories, or duplicating disk buffers on steady-state turns.
  - Computing expensive dedupe features (like snippet n-grams) before a collision proves they are needed.
  - Double-counting provider usage or eagerly paying for non-core tools when deferred exposure works. *(Bounded opt-in/out knobs such as token-threshold deferral with `deferLoading`/`alwaysLoadTools` are acceptable over a single rigid switch when the rigid switch either bloats context or forces needless discovery turns.)*
- **Proof commits:**
  - `b9f8265` `feat(agent): ship lean prompts and independent compaction gates` — separates `CompactionFlags` so `Minimal` keeps prompts lean and proactive compaction opt-in while preserving `overflow_recovery` as a safety net.
  - `b376ca8` `feat(mcp): add token-budget MCP deferral threshold and deferLoading/alwaysLoadTools` — token-threshold deferral with bounded per-server overrides.
  - `c027f48` `perf(agent): avoid empty history copies and account only new messages` — incremental `ContextAccountant` scans only newly appended suffix messages.
  - `79acf37` `perf(search): defer snippet grams until bucket collision` — skips gram computation unless two results actually collide in a bucket.
  - `fabe803` `perf(undo): share disk buffers with rollback and diff` — reuses one buffer instead of allocating twice.
  - `8583047` `feat(agent): account terminal provider usage once per call` — prevents duplicate usage accounting.
- **Sample decision:** *"Should we turn on proactive pre-turn compaction and full guided instructions for every model profile to be uniform?"* → **No.** Keep prompts lean and proactive compaction opt-in on `Minimal` (on by default only for `Guided`), while keeping `overflow_recovery` enabled everywhere unless explicitly turned off.

## 5. Isolate session/workspace state and preserve live identity across transitions

- **What it says NO to:**
  - Writing shell or subagent spill artifacts into a shared global temp directory where sessions or workspaces can collide.
  - Replacing or resetting live subagent handles on routine model switches.
  - Dropping deferred tool history when partitioning allowed tools or losing in-flight event ordering during transitions.
- **Proof commits:**
  - `7ab79db` `feat(tools): isolate redacted shell spills by session and workspace` — scopes spill outputs per session and workspace.
  - `343bb80` `fix(phase1a): fix O_NOFOLLOW, profile traversal, prune invalidation, and subagent spill isolation` — keeps subagent spills isolated and safe from traversal/symlink escape.
  - `d3ad532` `fix(session): preserve live subagent identity across model changes` — removed the eager `self.refresh_subagent_tool();` call that wiped live identity.
  - `6486fb5` `feat(agent): partition allowed tools without losing deferred history` — preserves deferred history across tool-set partitioning.
  - `c5b49ca` `fix(agent): defer drained message events, fix same-model role switches, and harden PowerShell masking` — preserves live event ordering and identity on same-model role switches.
- **Sample decision:** *"To simplify temp cleanup, should all subagents write truncated command outputs into one shared `~/.mehh/spills/` directory?"* → **No.** Isolate spills by session and workspace so concurrent or unrelated runs cannot collide or leak across boundaries.

---

## Corrections Log

Record every case where the maintainer overrides an agent choice made from these principles (feeds `/empirical-research`):

| Date | Principle # | Situation | Agent pick | Maintainer override | Commit / Note |
|------|-------------|-----------|------------|---------------------|---------------|
| 2026-12-29 | #2 | Blind calibration: equal-specificity global `AskBefore` vs. session `AlwaysAllow`, and reload ratchet vs. `session_sandbox_overrides` | `A` (global `AskBefore` wins; ratchet after session overrides) | `B` (session rule wins on equal specificity; ratchet clamps base config *before* explicit session overrides in trusted sessions) | `099175f` — added explicit session-scope tie-breaker to #2 |
| 2026-12-29 | #2 / #4 | Blind calibration: bounded `deferLoading`/`alwaysLoadTools` knobs & retry floor/ceiling (`250ms`–`60s`) | `C` / `B` (matched, flagged tension & gap) | Clarified bounded-override rule in #4 and TLS/SSRF + `Retry-After` clamp in #2 | `b376ca8`, `19ef302` |
