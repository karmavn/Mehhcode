# Mehhcode Dual-Core Benchmark Harness (`tools/bench/`)

## Status: `BLOCKED` for Baseline-A freeze

Live benchmark execution and `baselines/A.json` freezing are intentionally blocked until:
1. A pinned **Harbor** revision is installed alongside Docker/container runtime.
2. The **FreeHand** comparison baseline CLI is installed (note: `pi.cmd` was detected locally).
3. Official **Terminal-Bench** and **SWE-bench Verified** 50-task pinned IDs (selected by hash order of `dataset_revision:task_id`) and image digests are recorded in `manifest.json`.
4. The 20-task internal `dev.jsonl` (4 groups × 5: bugfix, retrieval, shell, multifile) with independent verifier commands is curated.
5. The sealed 10-task holdout package digest is supplied by the holdout custodian (never opened before stage `3-final`).
6. Model IDs per tier (`frontier`, `standard`, `compact`), token pricing digest, API budget, and owner-approved regression thresholds are frozen in `manifest.json`.

No synthetic tasks or fake Baseline-A metrics are fabricated.

## Offline Microbenchmark (Ready Now)

```powershell
python tools/bench/micro.py --out target/bench/A
```

Runs `dc_micro_measure` with `--features bench-history`, verifying zero owned calls, zero retained requests, 28 samples across 10/50/100/200 turns (1 warm-up + 7 recorded per size), and both `session` and `loop` history copy/allocation counters.

## Dry-Run Matrix Check

```powershell
python tools/bench/run.py run --stage A --suite harbor --variant mehh
```

Prints the locked variant matrix without building, running containers, or making network calls.

## Harbor Integration Contract

- Pass credentials strictly via environment variables **outside** `manifest.json`.
- Invocation argv (instruction sent over **stdin**, never interpolated into a shell):
  `mehh -p --mode json --harness-profile <profile> --provider <provider> --model <model> --bench-summary <trial-path> [--thinking <level>] [--no-mcp] [extra_argv...]`
- Collect `<trial-path>` before destroying the task container.
- Re-run a single task ID by invoking the Harbor adapter with `--task-id <id> --trial <n>` and recording binary SHA-256, source SHA, diff digest, and `build_variant`.
- On Windows, sample `PeakWorkingSetSize` via `harbor_agent.windows_peak_rss_mb(pid)` before closing the process handle.
- Never treat `exit_status == 0` as `solved == true`; `solved` comes solely from the external verifier reward. Any missing or non-zero `incomplete_calls` blocks compare/freeze.
