# Project Goals

Measurable `today -> goal` targets for Mehhcode v0.1, aligned with [SCOPE.md](../SCOPE.md), [OPTIMIZE_REPORT.md](../OPTIMIZE_REPORT.md) (historical 2026-12-04 snapshot), [2026-12-30-mehhcode-status.md](../docs/superpowers/plans/2026-12-30-mehhcode-status.md), and `tools/bench/baselines/4-profile.json` (2026-12-26 debug baseline).

**Baseline date:** 2026-12-29 (Windows NT 10.0.26200.0, debug build; historical snapshot: `target/debug/mehh.exe` built 2026-12-28 17:23, `46,653,952` bytes).

---

## Whole-Project Metric

| Metric | How to measure | Today | Goal | Caveat / Trade-off |
|--------|----------------|-------|------|--------------------|
| **Paired Terminal-Bench (50) + SWE-bench Verified (50) solve rate delta vs. baseline** (percentage points) | `python tools/bench/run.py run --stage A --suite harbor --variant mehh --execute` (after unblocking `tools/bench/manifest.json`; see `tools/bench/README.md`) | `unmeasured` (`manifest.json` is `BLOCKED`: Harbor CLI, FreeHand baseline CLI, pinned 50-task IDs, sealed 10-task holdout, 20-task `dev.jsonl`, and API budget not yet provided) | `>= 0 pp` vs. baseline (parity or better; exact owner threshold pending `manifest.json` freeze) | Cost per solved task must not regress past owner-approved `cost_per_solved_pct`; `incomplete_calls` must be `0`; `solved` comes strictly from external verifier reward, never `exit_status == 0`. |

---

## Per-Part Metrics (1 per major part)

| Part | Metric | How to measure | Today | Goal | Caveat / Trade-off |
|------|--------|----------------|-------|------|--------------------|
| **1. Guardrails & Wiring Contracts** (`mehh-cli`) | Failing guardrail / contract tests | `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts` | Historical 2026-12-29 snapshot had `1` failed (`59` passed, `1` failed: missing `list_mcp_resource_templates`); **resolved** in `crates/mehh-coding-agent/src/agent_session/tools.rs:43` (see [2026-12-30-mehhcode-status.md](../docs/superpowers/plans/2026-12-30-mehhcode-status.md)) | **`0` failed** | Do not weaken or skip assertions to turn green; fix the missing sync/wiring in lockstep. |
| **2. CLI Startup & Core Turn Loop** (`mehh-cli` / `mehh-agent`) | Offline faux prompt median latency (ms, debug `mehh.exe`, 7 runs) | `powershell -NoProfile -ExecutionPolicy Bypass -File measure.ps1` | **`1013.03 ms`** (uncontended; `--version`: `719.85 ms`, `--list-models`: `885.10 ms`; direct Python `--version`: `991.28 ms` median) | **`<= 50 ms`** (debug, warm cache, uncontended; matches `4-profile.json` neighborhood) | Investigate why `target/debug/mehh.exe` is ~20–55× slower than `4-profile.json` (`17.79` / `41.96` / `30.24 ms`) — rule out Windows Defender/SmartScreen scan overhead before changing code. Keep `sha_version` and `sha_faux_prompt` deterministic. |
| **3. Interactive TUI & Editor** (`mehh-interactive` / `mehh-tui`) | Hot 10,000-line frame render median (µs, 100×30 viewport) | `cargo test -p mehh-interactive --lib cleanup_measure_frame_render -- --ignored --nocapture` | **`1,723.25 µs`** (p95 `1,836.70 µs`; down from `2,894.75 µs` in `4-profile.json`) | **`<= 2,000 µs`** (2 ms) | Do not regress `10000_cold_100x30` (`210,431.20 µs` today vs. `251,116.55 µs` in `4-profile.json`) or `editor_10k_mixed_w80` (`13,912.05 µs` today vs. `21,098.75 µs` in `4-profile.json`). |
| **4. Web Search & Fetch** (`mehh-search`) | `single_bucket_100` dedup median (µs) | `cargo test -p mehh-search --lib cleanup_measure_dedup -- --ignored --nocapture` | **`27,081.10 µs`** (p95 `36,770.00 µs`, `out_len=1`) | **`<= 15,000 µs`** (15 ms) | Keep `unique_100_buckets` (`2,781.75 µs`, `out_len=100`) fast and preserve exact dedup output lengths (`100` and `1`). |
| **5. Core Tool Safety & Undo** (`mehh-tools`) | `8MiB_plus_8MiB` transaction prepare median (µs) | `cargo test -p mehh-tools --lib cleanup_measure_undo_prepare -- --ignored --nocapture` | **`953,856.10 µs`** (p95 `1,006,637.80 µs`, `ok=20/20`, `peak_len=16 MiB`) | **`<= 500,000 µs`** (500 ms, debug) | `8MiB_plus_8MiB_plus_1` must stay fail-closed (`ok=0`, `err=20`, `peak_len=0`); `undo_revisions` must stay bounded (`file_revisions_len=1024`, `snapshots_len=0`). |

---

## Supporting Baselines (measured 2026-12-29)

- **Benchmark harness offline tests:** `python -B -m unittest discover -s tools/bench -p "test*.py"` → **`62/62 OK`** (24.736s, measured 2026-12-31; historical 2026-12-29 snapshot was `54/54 OK`, 10.471s).
- **Debug binary size:** `target/debug/mehh.exe` = **`46,653,952` bytes** (`4-profile.json` had `101,374,464` bytes).
- **TUI cold/editor timings:**
  - `frame_1000_cold_100x30`: `22,866.40 µs` median (p95 `32,536.70 µs`)
  - `frame_1000_hot_100x30`: `304.95 µs` median (p95 `318.10 µs`)
  - `frame_10000_cold_100x30`: `210,431.20 µs` median (p95 `240,321.50 µs`)
  - `editor_10k_mixed_w80` (`cargo test -p mehh-tui --lib cleanup_measure_editor_render -- --ignored --nocapture`): `13,912.05 µs` median (p95 `19,428.00 µs`)
- **Undo extra cases:** `256x4KiB`: `234,351.65 µs` median (`ok=20/20`, `peak=1 MiB`); `8MiB_plus_8MiB_plus_1`: `589,751.65 µs` median (`ok=0`, `err=20`, `peak=0`).
- **Search extra case:** `unique_100_buckets`: `2,781.75 µs` median (p95 `5,195.50 µs`, `out_len=100`).
- **Output fingerprints (`measure.ps1`):** `sha_version=7b8e98f93183acda8a320cf22b68cdd91dd3a69862c2e40380066d655404c5f9`, `sha_faux_prompt=50b627142e68d71d345949179b5d6bd1eddb0d0bd0e03a37ff1db8b3639c168a` (both match `4-profile.json`; `sha_list_models` varied between runs — `dd3ad278...` vs. `e27c10ce...`).

---

## Biggest Current Gaps

1. **Historical guardrail failure (resolved):** The 2026-12-29 Part 1 failure (`list_mcp_resource_templates` missing from `agent_session/tools.rs` MCP strip list) is fixed at `crates/mehh-coding-agent/src/agent_session/tools.rs:43`; see [2026-12-30-mehhcode-status.md](../docs/superpowers/plans/2026-12-30-mehhcode-status.md) for the subsequent status snapshot.
2. **Unexplained startup spike:** Part 2 (`measure.ps1`) jumped from `30.24 ms` (`4-profile.json`) to **`1,013.03 ms`** (`--version` jumped from `17.79 ms` to `719.85 ms`–`991.28 ms`). Verify whether AV scanning on the rebuilt exe or a real startup regression caused it.
3. **Whole-project metric unmeasured:** Unblock `tools/bench/manifest.json` (Harbor + FreeHand + pinned suites + approved thresholds) to freeze Baseline-A.
