# Mehhcode

- **Think & scope:** Read code before assuming; ask only if real ambiguity remains. Smallest direct fix (no single-use wrappers or unrelated refactors); delete only your own obsolete code.
- **Test & lockstep:** Write a failing test before fixing a bug; verify until green. Before editing shared types, traits, policies, or wire formats, grep callers and update siblings in lockstep.
- **Shell:** Prefer the `fastsh` MCP (`run`/`run_batch`/`session`) for file search, log/JSON inspection, and git/build/test runs; fall back to PowerShell 5.1 only for what fastsh can't do (process/RAM/disk-size queries), chaining with `;`, never `&&`; run ad-hoc Python from `$env:TEMP` without nested quotes in `python -c`.
- **Checks:** `cargo check|clippy --no-deps -p <crate>`, `cargo test -p <crate> --lib|--test <file>`, `--bin mehh` for `mehh-cli` (locked `mehh.exe`: `--target-dir "$env:TEMP\<dir>"`, remove after; ICE: `$env:CARGO_INCREMENTAL='0'`). Never share `CARGO_TARGET_DIR` across subagents or run `--release`/full-workspace.
- **Multi-session:** Never touch unrelated dirty files, add/bump `Cargo.toml` deps, or run destructive git (`reset --hard`, `checkout/restore .`, `clean -fd`, `stash`, `--no-verify`, `push --force`).
- **Env & guardrails:** Isolate `HOME`, `USERPROFILE`, `HOMEDRIVE`/`HOMEPATH`, and provider vars behind `ENV_MUTEX`/`ENV_LOCK` (`cwd` in fake `home`/`.git`). Run `crates/mehh-cli/tests/workspace_guardrails.rs` & `crates/mehh-cli/tests/anti_drift_guardrails.rs` (standalone: `rustc --edition 2021 --test` + `$env:CARGO_MANIFEST_DIR`)..
