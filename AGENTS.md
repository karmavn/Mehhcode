# Mehhcode

- Rust workspace (`crates/*`), Windows PowerShell 5.1: chain commands with `;`, never `&&`; run ad-hoc Python from `$env:TEMP` without nested quotes in `python -c`.
- Run targeted checks after edits: `cargo check -p <crate>`, `cargo test -p <crate> --lib|--test <file>`, `cargo clippy -p <crate> --no-deps`; for `mehh-cli` run `--lib` and `--bin mehh` (if `target\debug\mehh.exe` is locked on Windows, pass `--target-dir "$env:TEMP\<dir>"` and remove afterward). Never share one `CARGO_TARGET_DIR` across parallel worktrees/subagents, and never run `cargo build --release` or full-workspace test suites locally.
- Multi-session repo: never commit, touch unrelated dirty files, add/bump `Cargo.toml`/`Cargo.lock` dependencies, or run destructive git commands (`reset --hard`, `checkout .`, `restore .`, `clean -fd`, `stash`, `add -A/.`, `--no-verify`, `push --force`).
- Before editing shared types, traits, policies, or wire formats, search workspace callers (`git grep` / `rg`) and update sibling adapters in lockstep.
- Isolate `HOME`, `USERPROFILE`, `HOMEDRIVE`/`HOMEPATH`, and provider env vars behind `ENV_MUTEX`/`ENV_LOCK` with test `cwd` inside fake `home`/`.git`.
- Structural, security, BOM, and lint guardrails live in `crates/mehh-cli/tests/workspace_guardrails.rs` (if unrelated workspace crates have WIP compile errors, verify standalone via `rustc --edition 2021 --test` with `$env:CARGO_MANIFEST_DIR`).
