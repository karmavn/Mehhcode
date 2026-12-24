# Mehhcode

- **Scope:** Read first; ask only on real ambiguity. Smallest direct fix (no single-use wrappers/unrelated refactors); delete only own obsolete code.
- **Test/lockstep:** Failing test first; verify green. Grep callers & update siblings in lockstep on shared types/traits/policies/wire formats.
- **Shell:** Use `fastsh` MCP (`run`/`run_batch`/`session`; `cwd` inside `Arguments`). PowerShell 5.1 only for process/RAM/disk (`;` not `&&`). Ad-hoc Python from `$env:TEMP`, no nested quotes.
- **Checks:** `cargo check -p <c>`, `cargo clippy --no-deps -p <c>`, `cargo test -p <c> --lib|--test <f>`, `--bin mehh` for `mehh-cli` (locked exe: `--target-dir "$env:TEMP\<d>"`, clean up; ICE: `$env:CARGO_INCREMENTAL='0'`). Batch 1–2 crates/call (3m timeout); no shared `CARGO_TARGET_DIR`, `--release`, or full-workspace.
- **Multi-session:** Never touch unrelated dirty files, `Cargo.toml` deps, or destructive git (`reset --hard`, `checkout/restore .`, `clean -fd`, `stash`, `--no-verify`, `push --force`).
- **Env/guardrails:** Isolate `HOME`/`USERPROFILE`/`HOMEDRIVE`/`HOMEPATH` & provider vars behind `ENV_MUTEX`/`ENV_LOCK`. Sync all 4 `AgentSession` tool pools (`eager_builtin_source`, `deferred_builtin_tools`, `tools`, `deferred_catalog`). Run `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts` (only `workspace_guardrails.rs` runs standalone).
- **Contracts:** Keep `Stop->ToolUse` (unless `saw_stop_sequence`); SSE uses `insert_custom_headers_protected`; guard `replace` with `has_overflowed()`.
