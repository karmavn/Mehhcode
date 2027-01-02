# Mehhcode Dual-Core Benchmark Harness (`tools/bench/`)

## Offline checks in Rust CI

Every CI run checks the Python harness. A manual run also records the history microbenchmark, undo preparation, result deduplication, editor and frame rendering, TUI and web fingerprints, and input latency under streaming. Download the `offline-measurements` artifact from that run. Compare results on the same runner type and build profile. The interactive MehhCat preview stays manual.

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

## Baseline-A execution (offline-tested only)

Use a trusted manifest and audited task directories. Harbor must be installed in the runner's Python environment from Git revision `36742e1723f8266add9a302756ebaa9bfff97a02` (VCS direct URL metadata), with Docker available. Build the Linux executable separately with `MEHH_BENCH_VARIANT` unset and `cargo build -p mehh-cli --bin mehh`. Keep each artifact immutable. Compute `sha256:<hex>` with `harbor_agent.sha256_file`.

- Only after authorization, set `status` to `READY`, clear `blocked_reasons`, and pin `harbor_revision`, `timeout_s`, `sandbox_digest`, `pricing_digest`, sealed digest, and positive thresholds in percentage points and percent (1 means 1%).
- Set each enabled model to `{provider, model, reasoning}`. Use `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or `GEMINI_API_KEY` outside the manifest. Set `artifacts.{mehh,pi,freehand}` to `{path, binary_digest, commit, diff_digest}`. Paths are relative to the manifest unless absolute.
- Pi and FreeHand require separately reviewed, self-contained Linux adapter executables, **not** the bare CLIs. Each must read stdin, accept `--provider`, `--model`, `--bench-summary`, `--thinking`, and emit schema v1 with null profile, exact per-call metering and the pinned prices. The runner cannot independently prove the adapter's accounting.
- Each official suite needs `path` containing one Harbor task directory per ID, plus `image_digests` keyed by ID. Each dev JSONL row contains `task_id`, `group`, `path` relative to the JSONL, and `image_digest`. Each task must pin `environment.docker_image` by digest in `task.toml` and provide `tests/test.sh`.
- After the microbench, use `run.py run --stage A --suite dev --variant mehh --execute`, then `--suite harbor` separately for `mehh`, `pi`, `freehand`. `run.py freeze --stage A` rechecks the matrix, raw metrics, joined rows and binaries before exclusively creating `baselines/A.json`. No other stage can execute or freeze yet.
- Offline tests: `python -B -m unittest discover -s tools/bench -p "test*.py"`.

## Paired workflow experiments

Use the ordinary Linux executable with `MEHH_BENCH_VARIANT` unset and an approved manifest. Pin two entries in a separate JSON file before collecting results. Replace the placeholders with lowercase SHA-256 values from trusted offline `--bench-summary` fixtures for the intended settings. The CLI hashes compact Rust JSON for the typed workflow configuration with the effective worker selection. Pin the primary model separately through the manifest.

```json
{
  "reference": {"name": "default", "config_digest": "sha256:<64 hex digits>"},
  "candidate": {"name": "adaptive", "config_digest": "sha256:<64 hex digits>"}
}
```

`python tools/bench/run.py workflow --config experiment.json --suite dev --tier standard` reads and compares completed trials offline. Only for authorized live collection, append `--execute reference` and then `--execute candidate` in separate runs. Both sides explicitly pass `--workflow`. Keep the same trusted sandbox and provision the intended worker in its global settings. Check `extra_calls` and `skip_reason` in the journal to confirm reviews ran. Use a new configuration for a different worker. Set acceptance thresholds before running dev and evaluate Harbor separately afterward.

Evidence lives under `target/bench/workflow-<config hash>-<suite>-<tier>-<side>`, where `<config hash>` is the first 16 lowercase hex characters of `sha256(json.dumps(config, sort_keys=True))`. Comparison replays both journals against the pinned matrix. Each win, loss or tie represents one paired trial. Solve-rate change is candidate minus reference. Cache rate divides cache reads by total input including cache reads and writes. Cost per solve includes failed attempts and is null if no trial passed or any call lacks a price. Missing verifier data or incomplete calls invalidate the comparison. These results cannot freeze Baseline A.

## Harbor Integration Contract

- Pass credentials strictly via environment variables **outside** `manifest.json`.
- Invocation argv (instruction sent over **stdin**, never interpolated into a shell):
  `mehh -p --mode json --harness-profile <profile> --provider <provider> --model <model> --bench-summary <trial-path> [--thinking <level>] [--no-mcp] [extra_argv...]`
- Collect `<trial-path>` before destroying the task container.
- Use `--task-id <id> --trial <n>` for isolated pilot runs under `target/bench/pilots/...` before authorizing a full paid run. Duplicate trials and incomplete journals require manual reconciliation.
- On Windows, sample `PeakWorkingSetSize` via `harbor_agent.windows_peak_rss_mb(pid)` before closing the process handle.
- Never treat `exit_status == 0` as `solved == true`; `solved` comes solely from the external verifier reward. Any missing or non-zero `incomplete_calls` blocks compare/freeze.

## Phase 3 Final Holdout & Phase 4 Profiling Contracts

- **Single-shot Holdout Authorization (`3-final`):** `run.py run --stage 3-final --suite holdout --variant bundle --verdicts <path> --receipt <custodian-path>` invokes `authorize_final(verdicts, seal_digest, receipt)` before touching holdout data. The receipt must reside outside the repository checkout, is opened atomically with `O_CREAT | O_EXCL`, and remains preserved on disk across interruptions to block replays even across changed output directories. `run.py compare --stage 3-final --against C` verifies matching `3-bundle` dev/harbor binary digests alongside `3-final` holdout pairs.
- **Build Selector Hygiene:** Every Phase 3 upgrade (`verify`, `loop`, `map`, `handoff`) explicitly checks `MEHH_BENCH_VARIANT` (`"verify" | "bundle"`, `"loop" | "bundle"`, `"map" | "bundle"`, `"handoff" | "bundle"`) and gates `"bundle"` through `MEHH_BENCH_BUNDLE_MECHANISMS` (`mehh_tools::bundle_mechanism_selected`). Rejected mechanisms are never compiled into or enabled in the final bundle, and runtime environments strip both selector variables.
- **Phase 4 Evidence Thresholds (`profile --stage 4`):** `profile_decision(failures, traces)` enables PTY research (`evaluate_pty`) strictly when attributed single-cause `detached_stdin`/`daemon_killed` failures exceed 5% of Terminal-Bench Phase 0–2 failures (`denominator > 0`, no mixed causes), and enables `CacheWarmer` (`evaluate_cache_warmer`) strictly when measured net cache-miss benefit minus idle warm-up cost is positive (`> 0`). Missing evidence records `insufficient_evidence`.

## Gemini 4 `models.json` Tier Entries (OpenAI-compatible)

When configuring Gemini 4 via an OpenAI-compatible provider entry in `models.json`, set `tier` explicitly (tiers below are assigned by pricing class, **not** benchmark evidence):

```json
{
  "providers": {
    "gemini": {
      "api": "openai-completions",
      "baseUrl": "https://generativelanguage.googleapis.com/v1beta/openai",
      "models": [
        { "id": "gemini-4-neon", "tier": "frontier", "contextWindow": 1000000, "maxTokens": 65536 },
        { "id": "gemini-4-carbon", "tier": "frontier", "contextWindow": 1000000, "maxTokens": 65536 },
        { "id": "gemini-4-hydrogen", "tier": "standard", "contextWindow": 1000000, "maxTokens": 65536 }
      ]
    }
  }
}
```
