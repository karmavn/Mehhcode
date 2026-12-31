---
trigger: model_decision
description: "Verified invariants, enforced guardrail contracts, and known false-positive checks for mehh-coding-agent, mehh-execpolicy, mehh-interactive, mehh-mcp, and mehh-sandbox code reviews and edits."
---

# Mehhcode Cross-Crate Review Contracts

- **OS FFI / `unsafe` confinement:** Production `unsafe` outside `mehh-sandbox` fails `workspace_guardrails.rs::production_unsafe_is_confined_to_sandbox_with_safety_comments`. Place cross-crate OS FFI helpers (e.g., `is_pid_alive`) in `mehh-sandbox/src/process_tree.rs` without adding a `libc` dep (use `unsafe extern "C"` with `// SAFETY:` comments on both the extern block and the call site).
- **Check enforced tests & guardrails before deleting "dead" code:**
  - `subagent/runner.rs`: `call_deferred_tool` unwrapping, `TurnModifiedFiles::with_catalog(`, `with_deferred_catalog`, and `|| coding` inside `wire_child_hooks` are enforced by `crates/mehh-cli/tests/anti_drift_guardrails.rs` and `dc_child_*` tests.
  - `mehh-coding-agent/src/models_config.rs`: `merge_discovered_models` must keep preserving built-in `model.tier`, while still accepting partial `Model::default()` discovery metadata (`context_window == 0`, `max_tokens == 0`, `input: vec![]`) expected by 4 existing tests; only reject contradictory limits (`context_window > 0 && max_tokens > context_window`).
  - `mehh-execpolicy/src/lib.rs`: `classify_verification` must keep allowing `cargo test --features x > /tmp/out.txt 2>&1` (tested by `dc_gate_classify`); restrict redirections to `/dev/null` or non-traversing `/tmp/*.{txt,log,out}`.
  - `mehh-sandbox/src/redact.rs`: `redact_covers_ai_provider_prefixes` explicitly requires pure-lowercase `xai-`, `fw_`, `csk-`, and `pplx-` tokens to redact as `[REDACTED:api_key]`. Do not add mixed-entropy gating without user approval to relax that test contract.
- **Verify these recurring false-positive review claims before patching:**
  - `mehh-coding-agent/src/tool_inspection.rs::skip_dotfile_glob_arg_mask`: `skip` initializes to `false` and `consumes_next_value` intentionally leaves `tokens[i + 1]` unskipped, so `rg -g "?env"` is still checked by `token_is_protected_dotfile_glob`.
  - `mehh-coding-agent/src/agent_session/mod.rs::set_permission_mode`: already sets `self.settings.permission_mode = Some(mode)` and clears `cli_session_overrides.permission_mode`.
  - `mehh-coding-agent/src/permissions/normalize.rs::url_matches_prefix`: parses URLs and compares `scheme()`, `normalized_url_host()`, and `port_or_known_default()` strictly — `https://example.com` cannot match `https://example.com.evil.com`.
  - `mehh-mcp/src/config.rs::McpServerConfig::is_enabled()`: simply `self.enabled.unwrap_or(true)` (equivalent to `enabled != Some(false)`).
- **Verified codebase conventions:**
  - Faux-model bypass checks in `mehh-coding-agent` test both `model.provider == "faux" || model.api == "faux"`. Tests built from `LeadWorkerManager::new_for_test` that override `provider` to exercise credential resolution must also change `api` away from `"faux"`.
  - `mehh-sandbox` does **not** pass `--clearenv` to `bwrap`; filter MCP `cfg.env` and pass it via process environment rather than `--setenv KEY VALUE` on argv.
  - `mehh-interactive/src/render/dock.rs`: 12-row `ToolApproval` layout is jointly guarded by `i28_approval_preview_preserved_on_short_12_to_15_row_terminals` (needs `tool` + command visible) and `regression_render_budget_small_terminals_and_utilities` (needs `Allow once` + `Deny` inside the selector box, not matched in the preview). Keep `choices_floor = len.clamp(1, 3) + 2` and show the first preview line on row 2 when `inner_preview_max == 2`.
  - Workspace memory `MOIM.md` lives at `.mehh/MOIM.md` (including `/handoff` seed reads and tests).
  - Sandbox backend files live under `crates/mehh-sandbox/src/backend/{bwrap,seatbelt,windows}.rs` (not `platform/`).
  - After edits touching `mehh-mcp` or `mehh-sandbox`, run `cargo test -p mehh-cli --test workspace_guardrails --test wiring_contracts` to catch `unsafe`/layer/lint regressions.
