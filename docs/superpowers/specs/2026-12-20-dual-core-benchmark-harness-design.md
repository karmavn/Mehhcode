# Dual-Core Benchmark & Harness Optimization (`HarnessPolicy`) Design (v4)

Date: 2026-12-20
Status: v4 Final Candidate ready for owner approval (Builder Check + 2 independent adversarial audits + primary-source verification completed; agent-settled choices marked `[Agent call]`)

## 1. Intent and Why

Maximize Mehhcode's coding-agent benchmark performance (SWE-bench Verified/Pro, Terminal-Bench, Aider Polyglot, Pass@1) while cutting token usage, cost per solved task, P50/P95 latency, and harness CPU/RAM overhead, with **zero security/sandbox regression** and **native forward-compatibility for T3 Code-style multi-model orchestration** (frontier Lead + mid/lower-tier Workers, mid-thread model switching, isolated worktree threads).

### Why a Dual-Core Single-Engine Architecture
Primary-source empirical evidence reveals a sharp capability split across model tiers (directional evidence to be validated on Mehhcode's own Phase 0–3 benchmarks):
- **Frontier models thrive with minimal harness scaffolding:** In *Freehand: The Bitter Lesson Comes to Agent Harnesses* ([arXiv:2612.02442v2](https://arxiv.org/html/2612.02442v2), Table 7), keeping FreeHand's exact execution loop + self-managed context and merely adding Codex's prescriptive prompt and 22-entry toolset (`+Codex Prompt+Tools`) onto `GPT-6-astra` **drops Terminal-Bench 4 from 57.1% to 54.6% (-2.5 pp)** while **increasing cost from $3.34 to $5.07 (+52%)** and input tokens from 0.99M to 2.11M (+113%); on Agents' Last Exam it drops from **67.5% to 63.7% (-3.8 pp)** and increases cost from **$2.06 to $3.44 (+67%)**. Similarly, `earendil-works/pi` (`packages/coding-agent/src/core/tools/index.ts`) keeps its default coding toolset at **4 tools** (`read`, `bash`, `edit`, `write`), investing instead in zero-cage infrastructure (`file-mutation-queue.ts`, `cache-warmer.ts`, diffable minimal `system-prompt.ts`).
- **Mid/lower-tier models benefit from structured scaffolding:** FreeHand Table 8 shows that on lower-tier models (`GPT-6 Sol`, `Claude Sonnet 5.5`, `DeepSeek V4.1 Flash`), structured first-party harnesses beat FreeHand on accuracy (~5.1–6.7 pp).
- **Mehhcode is currently stuck in the middle:** Mehhcode already has `HarnessProfile` (`Auto`/`Minimal`/`Guided`), a per-turn meter, `context_prune`, and cache-invariant `DeferredToolCatalog`, yet even in `Minimal` it still loads 15–18 tool schemas eagerly on every turn, keeps proactive compaction/pruning active, and leaves `Auto` static rather than model-tier-aware.

Building **one clean Rust engine** driven by a declarative `HarnessPolicy` captures FreeHand/Pi frontier efficiency without sacrificing lower-tier reliability. For multi-model workflows (`TEAM.md`):
- Independent child **subagents** resolve **both** `SessionHarnessPolicy` and `TurnHarnessPolicy` for their own model (within the strict permission/CLI-allowlist/mode intersection defined in §5.2A).
- Inside a shared-history **`LeadWorker`** session, `SessionHarnessPolicy` stays frozen to the Lead's profile so rescuing back to the Lead preserves the Lead's prompt cache, while `TurnHarnessPolicy` (`L0L1` verification, `CompletionGate`, `SemanticAntiLoop`, rescue escalation) hot-swaps live per active model.

---

## 2. Verified Evidence (Codebase & Primary Sources)

### Mehhcode Codebase (`file:line` facts, verified against commit `94cb154`)
- **Steady-state `Vec<Message>` clone every turn + `FauxProvider` measurement pitfall:**
  - `crates/mehh-agent/src/agent_loop.rs:287` passes `Arc::clone(&current_messages)` into `prepare_request`; `crates/mehh-coding-agent/src/agent_session/prompt.rs:806-807` unconditionally calls `Arc::make_mut(&mut ctx.messages)` *before* `ContextPruneState::apply_pending_in_memory` (`crates/mehh-coding-agent/src/context_prune.rs:201-204`) checks `pending_in_memory.is_empty()`. Because `agent_loop` holds a second `Arc`, every turn clones the entire `Vec<Message>`.
  - Verified NOT cloning in steady state: `prompt.rs:998` is only a zero-`Message::User` fallback; `[meter: ...]` writes into `tail_replacement` (`prompt.rs:1061,1080-1083`), and at `agent_loop.rs:315` both `req_ctx` and `last_completed_turn` (`agent_loop.rs:206`) are already dropped (`Arc::strong_count == 1`).
  - **Benchmark provider pitfall (`P0-01`):** `agent_loop.rs:874` calls `provider.stream_borrowed(...)`. Real providers (`anthropic.rs:42`, `openai.rs:59`, `openai_responses.rs:62`) implement zero-copy `stream_borrowed`, but `FauxProvider` (`crates/mehh-ai/src/faux.rs:99-103`) relies on the default `stream_borrowed` (`crates/mehh-ai/src/stream.rs:117-125` -> `ContextRef::to_owned_context` at `types.rs:497`, cloning `messages.to_vec()`) AND appends `RecordedRequest { context: context.clone() }` into RAM every turn. Microbenchmarks MUST use a zero-recording `BenchProvider` implementing `stream_borrowed` directly.
- **O(n²) per-turn context accounting & meter gap:** `crates/mehh-coding-agent/src/agent_session/prompt.rs:1024-1048` rescans `ctx.messages` every turn to count assistant turns, sum cost, and run `estimate_context_tokens` instead of anchoring on `effective_context_tokens` (`compaction.rs:95`); the meter omits `cached` tokens. `ContextPruneState::refresh_live_from_messages` (`context_prune.rs:166-190`) rebuilds `live_tool_results` from scratch every turn.
- **Verification bugs, stale snapshot, and deferred batch bug:**
  - `crates/mehh-coding-agent/src/post_edit_check.rs:14,851-912` uses `LEVEL1_TIMEOUT_MS = 4_000` and maps cancel, `aborted_reason.is_some()` (timeout), `exit_status == None`, and non-NotFound `Err` to `ToolchainCheckOutcome::Passed`. Level 0 syntax checks run unconditionally on lines `1299-1303`.
  - `crates/mehh-coding-agent/src/agent_session/prompt.rs:593` captures `after_auto_verify` once by value before `run_agent_loop`, preventing live `LeadWorker` L1 updates.
  - `crates/mehh-coding-agent/src/post_edit_check.rs:36-54` (`is_last_file_mutation_in_batch`) matches raw `tc.name` against `"write" | "edit" | "apply_patch"`, missing deferred `call_deferred_tool(name="apply_patch", ...)` (`P1-03`).
- **Tool schema bloat, subagent filtering, and deferred catalog constraints:**
  - `crates/mehh-coding-agent/src/agent_session/mod.rs:1264-1283` and `crates/mehh-tools/src/lib.rs:99-175` register ~15–18 tools eagerly regardless of `HarnessProfile`.
  - `crates/mehh-cli/src/main.rs:96-144` enforces `CliToolFilter` (`no_builtin`, `include`, `exclude`) on subagents; `crates/mehh-coding-agent/src/subagent/mod.rs:466-537` defines **5** subagent modes (`coding`, `review`, `research`, `planner`, `evaluator`) and strips `tool_search`/`call_deferred_tool`; `crates/mehh-coding-agent/src/subagent/runner.rs:789-865` does not unwrap `call_deferred_tool` inside child hooks (`P0-03`).
  - `crates/mehh-coding-agent/src/agent_session/tools.rs:160-207` exposes cache-invariant `DeferredToolCatalog` (`tool_search` + `call_deferred_tool`), with `prompt.rs:629-639` unwrapping parent hooks; `sync_mcp_tools_with_policy` / `clear_deferred_mcp_tools` currently assumes deferred tools are MCP-only (`anti_drift_guardrails.rs:2553-2582`); `refresh_web_tools()` (`agent_session/mod.rs:2728-2798`) inserts `web_*` eagerly.
- **`finish_turn` framing, queue overwrite (`P1-04`), and TUI prompt entry (`P1-06`):**
  - `crates/mehh-agent/src/agent_loop.rs:506-550` emits `TurnEnd` (`line 517`) before `finish_decision` (`line 523`), and line `547` **overwrites** `pending_messages = drain_queue(&config.steering_queue, ...)` (which would clobber any `finish_decision.inject_message` pushed earlier unless merged!). `PendingSource` (`agent_loop.rs:106-116`) restores unconsumed messages back to user queues in `restore_pending_messages`.
  - `crates/mehh-coding-agent/src/interactive/events/tasks.rs:1039` (TUI fresh user submit) calls `prepare_prompt_content_with_expand` directly (bypassing `prompt_content_with_expand`), while `tasks.rs:1082` and `prompt.rs:1604,1651` call `prepare_prompt_content_with_expand` for **overflow continuations/retries** (not new human prompts).
- **Unbounded read-only parallelism & `SpeculativePool`:** `crates/mehh-agent/src/agent_loop.rs:640-725,1485-1615` serializes mutating/shell tools, while read-only batches use unbounded `join_all` and `maybe_spawn_speculative` spawns eagerly with no semaphore.
- **Shell spill, cross-session isolation (`P0-04`), and Windows ACLs:**
  - `crates/mehh-tools/src/core/shell.rs:351-504` drops middle bytes without spilling; lines `1997-2002` kill detached background orphans (`nohup ... &`) on exit.
  - `crates/mehh-coding-agent/src/session_search.rs:23,857-914,957-994,1112`: `MAX_SPILL_BYTES = 4 MiB`, parameter is **`mode: "search_spill"`** (BM25 keyword search only), and `execute_search_spill` validates only that a file sits inside global `web::output::spill_dir()` — **no session or workspace ownership check**.
  - `crates/mehh-tools/src/web/output.rs:653-688,786-821`: Unix uses `$XDG_RUNTIME_DIR`/`$HOME/.cache/mehh/web-fetch` with `0o077` checks; Windows uses `std::env::temp_dir().join("mehh-web-fetch")` and rejects reparse points (`0x400`), relying on user-profile `%TEMP%` ACLs.
- **Compaction overflow coupling:** `crates/mehh-coding-agent/src/agent_session/compaction.rs:353,429` couples `prepare_overflow_compaction` and `is_overflow_turn` to `settings.auto_compact.unwrap_or(true)`; `compaction.rs:1048-1060` bounds `serialized_conv` to `conv_budget_chars` and `agent_session/compaction.rs:785-810` runs `truncate_kept_after_overflow`.
- **Settings escalation, `models.json` registry (`P1-05`), guardrails, and tests:**
  - `crates/mehh-coding-agent/src/settings.rs:531-630` merges `default_provider`, `default_model`, and `worker_model` without a tier/L1 ceiling guard.
  - `crates/mehh-coding-agent/src/models_config.rs:478,867`: `CustomModelEntry` and `ModelRegistry` merge construct `Model` directly — `ModelTier` must be wired here so `models.json` overrides work.
  - `crates/mehh-ai/src/types.rs:634`: 152 `Model {` initializations exist across crates; `crates/mehh-ai/src/faux.rs:323` (`faux_model()`) backs `agent_session/tests.rs` (incl. `lines 6935-6971`).
  - `crates/mehh-cli/tests/anti_drift_guardrails.rs` (20/20 pass) & `workspace_guardrails.rs` (27/27 pass): enforce `all_settings_fields_are_merged_and_consumed_end_to_end`, `SettingSpec` lockstep, `strip_mcp_tools`, explicit `mehh-execpolicy` dialect calls, zero duplicated shell classification, and env isolation.
  - `crates/mehh-execpolicy/src/lib.rs:70-119,316-320`: permission-scoring parser fails closed on redirections/env/vars; unguarded shell pipelines (e.g., `cargo test | tail`) return `pipeline=0` even when upstream fails (`upstream=7`, `P1-02`).

### External Primary Sources
- **FreeHand** (`microsoft/FreeHand`, [arXiv:2612.02442v2](https://arxiv.org/html/2612.02442v2)): Tables 7 & 8, `src/freehand/prompt.md`, `src/freehand/runtime/agent.py`. No sandbox/approval prompt; macOS/Linux/WSL2 only.
- **Pi** (`earendil-works/pi`): `packages/coding-agent/src/core/tools/index.ts` (4 default coding tools), `file-mutation-queue.ts`, `cache-warmer.ts`, `system-prompt.ts`.
- **T3 Code** (`pingdotgg/t3code`): multi-harness/multi-model control plane supporting mid-thread model switching, cross-model handoffs, and per-thread Git worktrees.

---

## 3. Goals, Non-Goals, and Anti-Goals

### Goals
1. Build a reliable, leak-free benchmark & telemetry harness (`Phase 0`) with provider-layer full LLM cost accounting (including `auxiliary_model`, compaction, retries, and subagents), a zero-recording `BenchProvider` microbench, official **Harbor** benchmarks (Terminal-Bench, SWE-bench Verified), and a 30-task internal smoke/regression suite.
2. Ship zero-tradeoff Rust & harness fixes (`Phase 1`) with isolated session-owned shell spills, truthful non-coercing verification, and bounded read-only concurrency shared with `SpeculativePool`.
3. Unify `Minimal` and `Guided` under one engine via declarative `HarnessPolicy`, separating **Session-scoped** (cache-prefix) controls from **Turn-scoped** (live hot-swappable) hooks (`Phase 2`), with a contradiction-free L1 non-escalation ceiling and strict subagent privilege intersection.
4. Deliver FreeHand/Pi-grade efficiency in `Minimal` (4 core tools + cache-invariant deferred catalog, ~200-word prompt, `OverflowOnly` compaction, `cached`-aware meter, plus verbatim `--tools bash` benchmark support).
5. Deliver A/B-proven reliability upgrades in `Guided` (`Phase 3`): pipeline-safe Soft Completion Gate, sliding-window Semantic Anti-Loop (covering both CLI and TUI prompts), task-ranked `analyze(repo_map)`, and enriched compaction/handoff state.
6. Keep session JSONL, `/handoff`, and `--mode json` unified for T3 Code-style multi-model orchestration.

### Non-Goals
- Rewriting `mehh-agent`'s core loop or adding a vector database / embedding model.
- Implementing a full T3 Code GUI/worktree control plane inside this project.
- Authoring 300 custom internal benchmark tasks upfront.
- Building dedicated PTY `terminal.*` tools or detached background shell daemons in Phases 1–3 (`[Agent call]`, deferred to Phase 4 unless Phase 0–2 Terminal-Bench telemetry proves >5% failures strictly from missing background/REPL support).

### Anti-Goals
- Any widening of `mehh-sandbox`, `mehh-execpolicy`, `PermissionInspector`, `PathPolicy`, CLI `--tools`/`--exclude-tools` allowlists, subagent mode restrictions, or `.mehh/settings.json` non-escalation guards.
- Cross-session or cross-workspace shell spill disclosure.
- Forking `AgentLoop` or duplicating tools between `Minimal` and `Guided`.
- Advertising unsupported or uncallable capabilities (e.g., `nohup ... &` while `shell.rs` kills orphans, or `session_search(...)` when deferred or absent).
- Keeping any `Guided` heuristic that fails paired Harbor A/B testing on its target model tier.

---

## 4. Approaches Considered

1. **Approach 1 — Frontier-First Minimal Core (FreeHand + Pi only):** 4 tools (or 1 `bash`), ~200-word prompt, overflow-only compaction, no verification/completion gates. *Tradeoff:* Simplest and highest frontier ceiling, but loses accuracy on mid/lower-tier/local models (FreeHand Table 8).
2. **Approach 2 — Single-Engine Model-Tier Adaptive Dual-Core (`HarnessPolicy`) [SELECTED]:** Shared lean Rust engine + declarative `HarnessPolicy` resolving `Auto` by `ModelTier` (`Minimal` for `Frontier`, `Guided` for `Standard`/`Compact`), separating Session-scoped (frozen prefix) from Turn-scoped (live hot-swappable) controls, with every `Guided` heuristic A/B-gated. *Tradeoff:* Two policy presets to benchmark and maintain, plus `ModelTier` annotations; captures both frontier efficiency AND lower-tier intelligence while supporting mixed-tier Lead + Worker/Subagent teams.
3. **Approach 3 — Unified Scaffolded Harness (Full GPT 6.3 Astra roadmap globally):** Enable all gates/workflows/tools everywhere. *Tradeoff:* Single behavior, but directly contradicts FreeHand Table 7 (-2.5 to -3.8 pp, +52–67% cost on frontier models) and maximizes complexity.

*(Dropping sandbox/permissions to clone FreeHand 1:1 was rejected upfront due to zero-security-regression constraint.)*

---

## 5. Detailed Design

### 5.1 Model Tier (`mehh-ai` + `mehh-coding-agent` Registry `P1-05`)
- Add optional, backward-compatible field on `Model` (`crates/mehh-ai/src/types.rs:634`):
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
  #[serde(rename_all = "lowercase")]
  pub enum ModelTier {
      Frontier,
      Standard,
      Compact,
  }
  ```
  `#[serde(default, skip_serializing_if = "Option::is_none")] pub tier: Option<ModelTier>`
- **Full `models.json` Wiring (`P1-05`):**
  - Add `#[serde(default)] pub tier: Option<ModelTier>` to `CustomModelEntry` (`crates/mehh-coding-agent/src/models_config.rs:478`).
  - Wire `tier: entry.tier.or_else(|| base_existing.and_then(|m| m.tier))` into `ModelRegistry` construction (`models_config.rs:867`) and preserve `tier` across `discovered-models.json` merges.
- **Tier Classification Rule (strictly separating evidence from heuristic defaults):**
  - **Evidenced built-in assignments** (`crates/mehh-ai/src/catalog.rs`, FreeHand Tables 7–8):
    - `Frontier`: `claude-opus-5-5`, `claude-fable-5-2` (flagship Opus-class), `gpt-6-astra` (flagship Astra variants), `gemini-4-carbon` / flagship Gemini Pro/Ultra reasoning entries.
    - `Standard`: `claude-sonnet-5-5`, `gpt-6-sol`.
    - `Compact`: `deepseek-v4.1-flash` (plus clearly commented heuristic defaults for flash/mini/small entries, overridable via `models.json`).
  - **Unknown / custom / unannotated models:** `tier: None` (conservatively resolved by `Auto` as `Guided` for prompt/tools/turn-scaffolding, subject to §5.2B's strict L1 ceiling).
- **Test Fixture Discipline:** Keep `faux_model()` (`crates/mehh-ai/src/faux.rs:323`) at `tier: None`. Add explicit helpers `faux_frontier_model()` (`tier: Some(Frontier)`) and `faux_standard_model()` (`tier: Some(Standard)`), updating `HarnessProfile::Auto` tests (`agent_session/tests.rs:6935-6971`) in lockstep. Audit all 152 `Model {` struct initializations across workspace crates.

### 5.2 Single-Engine `HarnessPolicy`: Session-Scoped vs. Turn-Scoped
All features run on one `AgentLoop`, one `AgentSession`, and one tool registry.

#### A. `SessionHarnessPolicy` (Prompt Prefix, Tool Surface & Compaction Mode)
- **Freeze, Hot-Swap, `LeadWorker`, and `Subagent` Rules `[Agent call]`:**
  - **Top-level session:** Frozen at session start, `/new`, and `/handoff`.
  - **Mid-thread model switches (`/model`, `LeadWorker`):** NEVER mutate `SessionHarnessPolicy` (system prompt + tool schemas stay byte-stable -> protects Lead's prompt cache on Lead -> Worker -> Lead rescue); only `TurnHarnessPolicy` updates live. *(Explicit tradeoff: in `LeadWorker`, a `Standard` Worker shares the Lead's frozen `SessionHarnessPolicy` while receiving `Guided` turn hooks — L0L1, Completion Gate, Semantic Anti-Loop, and Lead rescue.)*
  - **Subagents (`SubagentTool`, fixing `P0-03`):**
    - **Strict Privilege Intersection Invariant:** Child tools MUST ALWAYS be a subset of:
      `parent_allowed_universe ∩ CliToolFilter (no_builtin / include / exclude) ∩ subagent_mode_filter ∩ child_session_policy`, governed by `PermissionInspector` and `SandboxConfig`.
      `DeferredToolCatalog` NEVER resurrects any tool excluded by `--tools`, `--exclude-tools`, `--no-tools`, `--no-builtin-tools`, or subagent mode.
    - Each subagent spawns its own `AgentLoop` (`subagent/runner.rs:657`) and resolves **both** its own `SessionHarnessPolicy` and `TurnHarnessPolicy` from the child's active model (`worker_model` or parent model) across all **5 modes** (`subagent/mod.rs:466-537`):
      - Under child `Guided`: existing full mode-filtered toolset (intersected with `CliToolFilter`).
      - Under child `Minimal` (`Frontier`): lean mode-appropriate toolset intersected with `CliToolFilter`:
        - `coding`: `["read", "edit", "write", "bash"]` (or `powershell` if enabled) ∩ allowed pool.
        - `research` / `review` / `planner`: `["read", "grep", "find", "ls"]` ∩ allowed pool (strictly read-only).
        - `evaluator`: `["read", "bash"]` (or `powershell`) ∩ allowed pool (strictly read-only + shell; zero file-mutation tools).
    - Subagents continue to exclude `tool_search`/`call_deferred_tool` (no nested deferred-discovery indirection), AND child `before_tool_call`/`after_tool_call` hooks (`subagent/runner.rs:789-865`) MUST call the same shared `unwrap_deferred_call_target` helper as parent `prompt.rs:629-639` so any future deferred tool on a subagent can never bypass verification/audit/permission hooks.
  - **Explicit `/settings harness_profile <val>`:** Intentionally hot-swaps both `SessionHarnessPolicy` and `TurnHarnessPolicy` immediately (preserving existing interactive UX and `interactive/tests.rs:12814-12828`).
    - **Historical Deferred-Tool Schema Guard:** When hot-swapping `Minimal -> Guided` (or resuming into `Guided` on a session whose active history already contains any `ToolCall` for `tool_search` or `call_deferred_tool`), keep `tool_search` and `call_deferred_tool` registered as minimal read-only fallback schemas for that session so strict providers (`anthropic.rs:333,1116`, Gemini) never reject historical `tool_use` references.
  - **On `--resume` / `-c`:** Resolve `SessionHarnessPolicy` fresh from current CLI overrides, settings, and model (plus the historical deferred-tool schema guard above).

- **`tool_exposure`:**
  - `Core4WithDeferred` (`Minimal` default): eager `self.tools` = `["read", "edit", "write", "bash"]` (intersected with `--exclude-tools` / `--no-builtin-tools`) + cache-invariant `tool_search` and `call_deferred_tool` (when deferred pool is non-empty). Secondary non-excluded built-ins (`apply_patch`, `undo_edit`, `grep`, `find`, `ls`, `analyze`, `web_*`, `subagent`, `todo`, `context_prune`, `session_search`, `memory_skill`, `load_skill`) sit in the unified `DeferredToolCatalog`.
  - `ExactAllowlist`: whenever CLI `--tools <list>` is explicitly passed, expose that exact allowlist verbatim (so `--harness-profile minimal --tools bash` produces a true 1-tool FreeHand mode with zero `tool_search`/`call_deferred_tool` unless MCP tools exist). `[Agent call]`
  - `--exclude-tools` preserves `Core4WithDeferred` under `Minimal`, omitting excluded tools from both eager and deferred pools (never resurrected). `[Agent call]`
  - `Full` (`Guided` default): existing eager toolset (intersected with `CliToolFilter`).
  - **Unified Deferred Catalog & Lifecycle `[Agent call]`:**
    - `AgentSession` stores `deferred_builtin_tools` separately from `deferred_mcp_tools` and merges both into `DeferredToolCatalog`, so `sync_mcp_tools_with_policy` / `clear_deferred_mcp_tools` never drops deferred built-ins (update `strip_mcp_tools` and `anti_drift_guardrails.rs:2553-2582` in lockstep).
    - `refresh_web_tools()` routes enabled non-excluded `web_*` tools into `deferred_builtin_tools` under `Core4WithDeferred` instead of inserting them eagerly into `self.tools`.
    - `build_subagent_tool` passes the **parent's non-excluded, `CliToolFilter`-compliant built-in pool** (never widening beyond `--tools`/`--exclude-tools`/`--no-builtin-tools`).

- **`prompt_style`:**
  - `DescriptiveMinimal` (`Minimal`): ~200-word descriptive runtime prompt (available tools, `bash` `timeout` up to 600s, concise output/paths, zero prescriptive workflow rules; **explicitly omits detached/background job instructions** while `shell.rs` kills orphans `[Agent call]`).
  - `GuidedRules` (`Guided`): concise operational guidance (inspect before edit, prefer `apply_patch` for multi-file edits, pass `query` to `analyze(repo_map)` when exploring large repos, verify code changes).

- **`compaction_mode` — Complete 2×3 Truth Table `[Agent call]`:**
  Decouple the 3 independent runtime flags in `agent_session/compaction.rs` (`adaptive_preturn_pruning`, `proactive_compaction`, `overflow_recovery`) instead of gating all three on `settings.auto_compact.unwrap_or(true)` (`compaction.rs:353,429`):

  | Resolved Profile | `settings.auto_compact` | `adaptive_preturn_pruning` | `proactive_compaction` | `overflow_recovery` (`is_overflow_turn`) |
  |---|---|---|---|---|
  | `Minimal` | `None` (`OverflowOnly`) | **Off** (preserves prefix cache) | **Off** | **On** (last-resort safety net) |
  | `Minimal` | `Some(true)` | **On (75%)** | **On** | **On** |
  | `Minimal` | `Some(false)` | **Off** | **Off** | **Off** |
  | `Guided` | `None` (`Proactive`) | **On (68%)** | **On** | **On** |
  | `Guided` | `Some(true)` | **On (68%)** | **On** | **On** |
  | `Guided` | `Some(false)` | **Off** | **Off** | **Off** |

#### B. `TurnHarnessPolicy` & Contradiction-Free L1 Ceiling (`P0-02`)
Stored in a **live shared handle** (`Arc<Mutex<TurnHarnessPolicy>>`, **fixing stale `after_auto_verify` at `prompt.rs:593`**) and updated inside `prepare_next_turn` whenever `LeadWorker` switches models.

**Orthogonal L1 Subprocess Ceiling vs. Desired Verification Level (`P0-02`):**
Never use `auto_verify = Some(false)` to enforce L1 non-escalation (which would accidentally disable L0!). Instead, compute two separate values:
1. **`l1_subprocess_ceiling: L1SubprocessCeiling`** (`Allowed` | `DeniedByGlobalPolicy` | `DeniedByProjectNonEscalation`) — computed strictly from **global settings + CLI overrides (`--harness-profile`, `--model`, `--provider`, `--worker-model`)** and preserved across `reload()` via `CliSessionOverrides` (kept non-`pub` / `#[serde(skip)]` or in `SettingsLoadMeta` so `Settings` JSON schema stays clean). Project `.mehh/settings.json` changing `harness_profile`, `auto_verify`, `default_provider`, `default_model`, or `worker_model` can **NEVER** raise `l1_subprocess_ceiling` to `Allowed`.
2. **`effective_verify_level`** — resolved by combining `resolved_turn_profile`, `effective_auto_verify` (already clamped against project escalation), `l1_subprocess_ceiling`, and runtime trust/permission/sandbox gates (`trusted && !no_approve && mode ∈ {SmartApprove, Auto} && sandbox != ReadOnly && !never_allow`):

| Global `harness_profile` (+ CLI) | Global `auto_verify` | Active Model Source & Tier | `l1_subprocess_ceiling` | Desired Level | Effective `post_edit_verify` (in trusted writable ws) |
|---|---|---|---|---|---|
| Any | `Some(false)` | Any | `DeniedByGlobalPolicy` | `Off` | **`Off`** (both L0 & L1 off) |
| Any (incl. `Minimal`) | `Some(true)` | Any | `Allowed` | `L0L1` | **`L0L1`** (explicit user global opt-in wins; no contradiction) |
| `Minimal` | `None` | Any | `DeniedByGlobalPolicy` | `L0Only` | **`L0Only`** (project `.mehh/settings.json` cannot escalate to L1; L0 stays on) |
| `Guided` (or CLI `--harness-profile guided`) | `None` | Any | `Allowed` | `L0L1` | **`L0L1`** |
| `Auto` / `None` | `None` | Global/CLI model = `Frontier` | `DeniedByProjectNonEscalation` | `L0Only` | **`L0Only`** (even if `.mehh/settings.json` sets `Guided` or swaps `default_provider`/`default_model`/`worker_model` to non-Frontier -> clamped to **`L0Only`**, L0 preserved!) |
| `Auto` / `None` | `None` | Global/CLI model (or global/CLI `worker_model`) = `Standard`/`Compact`/`None` | `Allowed` | `L0L1` | **`L0L1`** (clamped to `L0Only` if untrusted, `ReadOnly`, `Approve`/`Chat`, or `--no-approve`) |

- **`completion_gate`:** `Minimal` → `Off`; `Guided` → `SoftNudge { max_nudges: 1 }`.
- **`anti_loop`:** `Minimal` → `ExactOnly` (+ passive semantic telemetry once Phase 3.2 lands); `Guided` → `SemanticNudge { window: 8, warn_at: 3, deny_at: 5 }`.

---

## 6. Phased Roadmap & A/B Verification Gates (Strict Dependency Order)

### Phase 0: Reliable Benchmark Runner, Provider-Layer Telemetry & Baseline-A
*(Zero dependencies on Phase 2 or Phase 3 code.)*
1. **CLI flag:** Add `--harness-profile auto|minimal|guided` to `crates/mehh-cli/src/lib.rs`, persist in `CliSessionOverrides` across `reload()`, and wire through `bootstrap.rs`.
2. **Provider-Layer Cost & Usage Accounting (`P1-01`) + Wire Compatibility `[Agent call]`:**
   - Keep `--mode json` stdout strictly `AgentEvent`-only (zero breaking change).
   - Add a lightweight **provider-layer `UsageMeterProvider` / `SessionUsageLedger`** recording **every** LLM stream call across `main`, `worker`, `subagent`, `compaction` (incl. `auxiliary_model`), and `retry`/overflow attempts, with zero double counting.
   - Add optional `--bench-summary <path>` emitting per-trial JSON: `raw_harness_profile`, `effective_harness_profile: Option<String>` (`null` until Phase 2.1), `turns`, provider-ledger usage breakdown by `call_kind` (`input`, `cached`, `cache_write`, `output`, `cost_usd`), `compactions`, `repetition_loop_events`, `semantic_loop_events: Option<u64>` (`null` until Phase 3.2), `wall_ms`, `peak_rss_mb`.
3. **Evaluation Suites (`tools/bench/`):**
   - **Zero-Recording Offline Rust Microbench (`P0-01`):** Uses a dedicated `BenchProvider` implementing zero-copy `stream_borrowed` directly (does NOT clone `ContextRef::messages` and does NOT retain `RecordedRequest`s in RAM), plus dedicated harness-only `Vec<Message>` clone & allocation counters across **10 / 50 / 100 / 200-turn** sessions.
   - **Harbor-compatible adapter (Authoritative Promotion Benchmark):** Runs Mehhcode headlessly on official **Terminal-Bench** and **SWE-bench Verified** (fixed ≥50-task subset, `k=3` rounds where budget allows, paired trial scoring) under identical model, reasoning level, sandbox, and unified provider-ledger cost accounting as FreeHand and Pi.
   - **Curated 30-task internal suite (Fast Smoke & Regression Filter):** 20 dev + 10 **sealed holdout** tasks (`k=3` repeats; holdout touched ONLY at final Phase 3 validation).
4. **Gate (Freeze Baseline-A):** Run and freeze **Baseline-A** across microbench, internal smoke suite, and Harbor official benchmark (on both Frontier and Standard/Compact models).

### Phase 1: Zero-Tradeoff Infrastructure (All Profiles)
Split into **Phase 1A (Pure Perf/Infra)** and **Phase 1B (Truthful Verification + Adaptive Timeouts)**:

#### Phase 1A (Pure Performance & Hygiene)
1. **Eliminate unnecessary `Vec<Message>` clone (`prompt.rs:806`):** Guard `Arc::make_mut(&mut ctx.messages)` behind `prune_guard.has_pending_in_memory()`. Add a unit test asserting `Arc::ptr_eq` across steady-state multi-turn runs with `[meter: ...]` enabled.
2. **Incremental `ContextAccountant` & Lazy `live_tool_results` (`prompt.rs:1024-1048`, `context_prune.rs:166`):**
   - Maintain incremental `assistant_turns`, `total_cost`, `total_input`, `total_cached`, `total_output` synced/invalidated on compaction, `ContextEdit`, or session switch.
   - Anchor meter context size on `effective_context_tokens` and render `cached` tokens in `[meter: ...]`.
   - Convert `ContextPruneState::live_tool_results` to **lazy build on demand** when `context_prune` is actually called.
3. **Unified `scheduling_policy` + Global Read-Only Cap + `SpeculativePool` Semaphores (`mehh-agent`, `agent_loop.rs:640-725,1485`):**
   - Add backward-compatible `AgentTool::scheduling_policy(&self, args) -> ToolSchedulingPolicy` (`{ mode, concurrency_bucket }`). `DeferredCallTool` unwraps its target and delegates `scheduling_policy(&target.args)` (parallel ONLY when target has `mode == Parallel && is_read_only() == Some(true)`).
   - Enforce **both** a **global read-only cap** (`min(8, available_parallelism)`) AND per-bucket caps (`read`/`ls`: 8; `grep`/`find`/`analyze`: `min(4, available_parallelism)`; `web_*`: 4 total / 2 per host) via shared `Arc<Semaphore>`s.
   - `SpeculativePool` (`maybe_spawn_speculative`) acquires permits from the **exact same `Arc<Semaphore>`s** on spawn (held inside the spawned future, released on completion/cancel/drop).
4. **Session-Isolated, RAM-First Full Shell Output Spill (`shell.rs:351-504`, `session_search.rs:857-994`, fixing `P0-04`) `[Agent call]`:**
   - **Fail-Closed Directory & Ownership Verification:** Store shell spills under `spill_dir()/sessions/<session_id_hash>/shell-<seq>-<uuid>.log`. Before enabling spilling, verify directory ownership/safety: reject symlinks/reparse points (`0x400`), Unix non-owned dirs or `mode & 0o077 != 0`, and Windows `%TEMP%` outside the current user profile (`USERPROFILE`/`LOCALAPPDATA`); if verification fails, fail closed (`SpillAccessHint::Disabled`, no spill written).
   - **Session Ownership & Quotas:** Register every shell spill in an in-memory `SessionSpillRegistry` bound to `(session_id, canonical_cwd)`. `execute_search_spill` MUST verify shell spill files belong to the **active session and workspace** (blocking cross-session/cross-workspace reads!). Enforce **4 MiB per command**, **32 MiB / 16 files per session** (LRU eviction), 24h TTL, and best-effort cleanup on session drop/switch.
   - **RAM-First Full-Output Write:** Buffer up to 4 MiB in RAM during `Sequential` `bash` execution → **redact once in RAM** → atomically write **full output (head + middle + tail, up to 4 MiB)** once to the session spill file (zero plaintext-on-disk window on SIGKILL/crash, zero split stack traces).
   - Do **NOT** widen `PathPolicy` or OS sandbox backends (`bwrap`/`seatbelt`/`windows`).
   - Pass `SpillAccessHint` (`EagerSessionSearch` | `DeferredSessionSearch` | `DirectPathOnly` | `Disabled`) via `ToolRuntimeOptions` so the footer ONLY advertises a callable mechanism (using exact **`mode: "search_spill"`**), and suppress spilling for internal `post_edit_check` subprocesses. Update `session_search` tool description (`session_search.rs:972,982,994`) to `"web_fetch / shell output files"`.
- **Phase 1A Gate:** Zero-recording `BenchProvider` microbench MUST prove **≥20% lower harness wall time** and **≥50% fewer harness `Vec<Message>` clones/allocations at 200 turns** vs Baseline-A (zero regression at 10 turns); spill cross-session isolation + fail-closed tests pass; all guardrail tests pass.

#### Phase 1B (Truthful Verification + Adaptive Timeouts + Deferred Batch Fix)
5. **Truthful `ToolchainCheckOutcome`, Clamped Adaptive Timeouts & Deferred Batch Unwrap (`post_edit_check.rs:14,36-54,851-912`, `settings.rs`):**
   - Expand enum to `Passed | Failed(String) | TimedOut(u64) | Cancelled | NotFound | Skipped | InfrastructureError(String)`. Never coerce `TimedOut`/`Cancelled`/`InfrastructureError` to `Passed`; surface concise unverified note.
   - **Fix `P1-03`:** Update `is_last_file_mutation_in_batch` (`post_edit_check.rs:36-54`) to unwrap `call_deferred_tool` targets via `&DeferredToolCatalog` before locating the final file mutation (`write` | `edit` | `apply_patch`) in `assistant_message.content`.
   - Replace fixed `4_000ms` with per-toolchain defaults (`python`: 4s, `go`: 8s, `ts`: 12s, `rust`: 15s), configurable via `Settings::verify_timeouts: Option<VerifyTimeouts>` (merged in `SettingsManager::merge`, consumed in `post_edit_check.rs`, wired to `anti_drift_guardrails.rs`).
   - Clamp both bounds to `[1_000ms, 60_000ms]` everywhere, block `.mehh/settings.json` from raising global caps, and clamp subagent checks to `min(toolchain_timeout, remaining_subagent_deadline)`.
- **Phase 1B Gate (Freeze Baseline-B):** A/B Phase 1B against Phase 1A on Standard/Guided suite, then freeze **Baseline-B** before Phase 2.

### Phase 2: Single-Engine `HarnessPolicy` + Frontier `Minimal` Core
1. Implement `ModelTier` on `mehh-ai::Model`, `catalog.rs`, `CustomModelEntry` + `ModelRegistry` (`models_config.rs:478,867`, `P1-05`), `faux_frontier_model`/`faux_standard_model`, and 152-site lockstep audit.
2. Implement `SessionHarnessPolicy`, live `Arc<Mutex<TurnHarnessPolicy>>` (fixing `prompt.rs:593`), orthogonal `L1SubprocessCeiling` (`P0-02`) in `settings.rs` + `CliSessionOverrides`, and `effective_harness_profile` in `--bench-summary`.
3. Unify `DeferredToolCatalog` (`deferred_builtin_tools` + `deferred_mcp_tools`), enforce strict `SubagentTool` privilege intersection across all 5 modes (`coding`/`research`/`review`/`planner`/`evaluator`) + shared child hook deferred-unwrap helper (`P0-03`), update `refresh_web_tools`, add `Minimal -> Guided` historical deferred-tool schema fallback, and update `anti_drift_guardrails.rs` (`strip_mcp_tools`).
4. Implement `DescriptiveMinimal` ~200-word prompt and decoupled 2×3 `compaction_mode` table (`compaction.rs:353,429`); update `agent_session/tests.rs:6935-6971` in lockstep.
5. Wire live `TurnHarnessPolicy` updates into `LeadWorker` (`prompt.rs:1099`) and `SubagentTool` (`subagent/runner.rs`).
6. **Phase 2 Gate (Freeze Baseline-C):**
   - **Frontier model (`Minimal` vs Baseline-B, plus `--tools bash` vs `Core4WithDeferred`):** Harbor official benchmark (≥50 tasks, multi-round) + internal smoke suite; must improve or maintain score while materially cutting provider-ledger cost.
   - **Standard/Compact model (`Auto -> Guided` vs Baseline-B):** Harbor official benchmark + internal smoke suite verifying zero regression; freeze **Baseline-C** (authoritative baseline for Phase 3).
   - Zero security / non-escalation / subagent-intersection / anti-drift guardrail regressions.

### Phase 3: A/B-Gated `Guided` Intelligence & Shared Handoff Contract
Every mechanism below defaults ON **only in `Guided`** and is A/B-evaluated individually against **Baseline-C** on Standard/Compact models (20-dev smoke filter → **Harbor official ≥50-task multi-round gate**; 10-task holdout strictly sealed until final Phase 3 bundle check):

1. **Pipeline-Safe Soft Completion Gate (`mehh-agent` + `mehh-execpolicy` + `mehh-coding-agent`, fixing `P1-02` & `P1-04`) `[Agent call]`:**
   - Extend `FinishTurnDecision` (`crates/mehh-agent/src/types.rs:236`) with `pub inject_message: Option<Message>`.
   - **Safe Queue Merge & Framing (`P1-04`):** At `agent_loop.rs:547`, drain `steering_queue` FIRST; if steering OR `follow_up_queue` is non-empty, suppress `finish_decision.inject_message` (user input supersedes completion nudge). Otherwise append `(PendingSource::HarnessGate, msg)` via `pending_messages.push(...)` (never overwrite!) so `MessageStart`/`MessageEnd` emit **inside the next turn's `TurnStart..TurnEnd` frame**. Update `restore_pending_messages` (`agent_loop.rs:111-116`) to **drop** unconsumed `PendingSource::HarnessGate` entries on cancel/max_turns. Tag synthetic nudges with explicit `[harness:verify]` provenance.
   - **Pipeline-Safe Verification Classifier (`P1-02`):** Add a dedicated redirection/env-tolerant verification-command classifier in `crates/mehh-execpolicy/src/lib.rs` (strictly separate from fail-closed permission scoring) returning `DirectVerification` vs `PipedVerification` vs `NonVerification`:
     - Only `DirectVerification` (e.g., `RUST_LOG=debug cargo test 2>&1`, or pipelines explicitly guarded with `set -o pipefail`) exiting `0` clears `mutated_files_since_verify`.
     - Unguarded pipelines (e.g., `cargo test 2>&1 | tail`, where `pipeline=0` masks `upstream=7`) fail closed and do **NOT** clear `mutated_files_since_verify`.
   - **False-Positive Protection:** Filter `mutated_files_since_verify` to executable code/build/config extensions (ignoring `.md`/docs/txt). For `--tools bash` fallback, snapshot `git status --porcelain` (plus mtime/size) **at prompt start** and track only newly mutated code files since that snapshot. Passing automatic L1 records `l1_passed` without clearing the need for explicit test verification.
   - Fire **only** when `mutated_files_since_verify` is non-empty, assistant emitted zero tool calls with normal stop reason, steering/follow-up queues are empty, and `nudges_used < 1`. Active in top-level sessions and `coding` subagents only.
2. **Sliding-Window Semantic Anti-Loop (`tool_inspection.rs` + `prompt.rs` + TUI `tasks.rs`, fixing `P1-06`) `[Agent call]`:**
   - Observe failing tool outputs in `after_tool_call`, computing a deterministic normalized failure signature and populating `semantic_loop_events` passively across all profiles.
   - Maintain a **sliding window of the last 8 failing tool calls** (`window = 8`), catching both `A → A → A` and oscillating `A → B → A → B → A` loops across differing file edits.
   - **Unified CLI + TUI Reset Hook (`P1-06`):** Add `is_continuation: bool` to `prepare_prompt_content_with_expand` (or explicit `on_new_external_user_prompt()`): reset the sliding window ONLY on **(a) fresh external user prompt** (`is_continuation == false` in BOTH `prompt.rs:1567` AND TUI `interactive/events/tasks.rs:1039` — NEVER on overflow retries/continuations at `prompt.rs:1604,1651` / `tasks.rs:1082` and NEVER on `PendingSource::HarnessGate`!), **(b) a passing `DirectVerification` command**, or **(c) a passing re-run of the previously failing command family**. Ordinary inspection commands (`read`, `rg`, `ls`, `git diff`) exiting 0 do NOT reset the window.
   - At `warn_at = 3`: append non-blocking strategy-reassessment hint to tool result.
   - At `deny_at = 5`:
     - Under `LeadWorker`: set `semantic_repetition_break` so `LeadWorkerManager::record_turn_outcome(..., is_repetition_break = true)` rescues back to Frontier Lead, and **immediately clear the flag once consumed in `prepare_next_turn`**.
     - Standalone (no Lead): terminate via `AfterToolCallResult::terminate = Some(true)` **and emit a clear user-facing diagnostic explanation**.
3. **Task-Aware `analyze(repo_map)` (`mehh-tools/src/analyze.rs:637`):**
   - Add optional backward-compatible `query: Option<String>` parameter to `repo_map`, update `AnalyzeTool::parameters()` description, and add a usage hint in `GuidedRules`.
   - Share `tokenize_terms` + `Bm25Index` (from `tool_search.rs`) so `repo_map` ranks candidate files by BM25 + exact symbol match + recently-modified + test-proximity before filling the 6,000-byte cap.
4. **Shared Task-State Compaction & Deterministic `/handoff` (`compaction.rs`, `interactive/commands/mod.rs`) `[Agent call]`:**
   - Add `## Rejected Hypotheses` and `## Verification Status` to `SUMMARIZATION_PROMPT` and `UPDATE_SUMMARIZATION_PROMPT`.
   - Keep `/handoff` **instant and offline**: populate both sections deterministically from lightweight passive in-memory session telemetry + latest compaction summary if any.
5. **Phase 3 Gate:** Each item must hold or improve paired Harbor score & provider-ledger cost-per-solved-task on Standard/Compact models vs **Baseline-C** (with final bundle verified once on the sealed 10-task holdout + Harbor); revert or leave opt-in any regressing item.

### Phase 4: Evidence-Driven Profiling & Optional Extensions
- Profile TUI viewport rendering, JSON flushing, Tokio startup, and binary size via real traces + `measure.ps1`; optimize only proven bottlenecks.
- Evaluate Pi-style idle `CacheWarmer` for interactive TUI sessions based on real cache-miss economics.
- Evaluate session-scoped sandboxed background jobs / PTY ONLY if Phase 0–2 Terminal-Bench failure taxonomy shows >5% failures strictly from detached-stdin or killed background daemons.

---

## 7. Lockstep & Guardrails Checklist (Must Hold Across All Phases)

- `crates/mehh-cli/tests/anti_drift_guardrails.rs` (must remain 20/20+ PASS):
  - `all_settings_fields_are_merged_and_consumed_end_to_end` (`Settings::verify_timeouts` merged + consumed; `L1SubprocessCeiling` kept non-`pub`/`#[serde(skip)]` or in `SettingsLoadMeta`).
  - `strip_mcp_tools` check (`lines 2553-2582`) updated in lockstep when separating `deferred_builtin_tools` from `deferred_mcp_tools`.
  - `production_execpolicy_calls_pass_explicit_dialect` & `production_shell_classification_uses_execpolicy_helpers` respected by the new verification-command classifier in `mehh-execpolicy`.
- `crates/mehh-cli/tests/workspace_guardrails.rs` (must remain 27/27+ PASS): env isolation (`ENV_MUTEX`/`ENV_LOCK`) on all new CLI/settings tests.
- `crates/mehh-ai` + `crates/mehh-coding-agent/src/models_config.rs`: 152 `Model {` initializations audited; `CustomModelEntry::tier` (`line 478`) & `ModelRegistry` merge (`line 867`) wired with round-trip tests.
- `crates/mehh-coding-agent/src/agent_session/tests.rs:6935-6971`: updated in lockstep with `faux_frontier_model()` / `faux_standard_model()`.
- `crates/mehh-coding-agent/src/interactive/tests.rs:12814-12828`: preserved by immediate hot-swap on explicit `/settings harness_profile`.

---

## 8. Decisions Left to the Builder

- Exact Rust module/file layout for `HarnessPolicy`, `ContextAccountant`, `UsageMeterProvider`, and shared BM25 helpers across `mehh-tools` and `mehh-coding-agent`.
- Exact error-normalization regex/stripping rules inside `SemanticAntiLoop` (must be deterministic, O(output_cap), and unit-tested).
- Exact BM25 field weights inside `analyze(repo_map)` (tuned against Phase 0 retrieval dev tasks).
- Exact single-line formatting of the upgraded `[meter: ...]` text (must include turn, context %, cached tokens, elapsed, cost).
- Choice of Python vs Rust for `tools/bench/` orchestration scripts (must add zero new dependencies to workspace `Cargo.toml` files).
