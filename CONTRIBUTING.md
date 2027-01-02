# Contributing to Mehhcode

Rustup reads the pinned toolchain from `rust-toolchain.toml`. Keep the workspace Rust version and the pin in sync when upgrading. Use the locked dependency graph. For changes to permission checks, run the following from the repository root.

```sh
cargo test --locked -p mehh-execpolicy --lib
python3 tools/test_policy_mutations.py
cargo test --locked -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts
python3 .agents/hooks/stop_wiring_guard.py --self-test
```

Run the affected crate's library tests and Clippy with `--all-targets -- -D warnings`. For the CLI use `cargo test --locked -p mehh-cli --bin mehh`. Prefer explicit test paths and injected environment readers. Use the shared environment lock for tests that change process variables.

## Parser and policy checks

Run the byte mutation tests with the following commands. Each parser receives 512 reproducible mutations. The `property_` tests also cover fragmentation, frame limits, patch truncation and session IDs.

```sh
cargo test --locked -p mehh-ai -p mehh-mcp --lib fuzz_
cargo test --locked -p mehh-tools -p mehh-coding-agent --lib fuzz_
```

The policy mutation script compiles a temporary copy of the permission engine, checks the unmodified tests, then verifies that the suite detects each deliberately changed verdict. It leaves the checkout unchanged.

## Measurements

Run `python3 -m unittest discover -s tools/bench` for the harness tests. Dispatch Rust CI manually to collect the Linux offline measurements artifact. See [benchmark prerequisites](tools/bench/README.md) before running external suites. [Earlier measurements](OPTIMIZE_REPORT.md) and [archived design notes](docs/superpowers/README.md) describe earlier revisions.

## Release checklist

1. Review the changelog, update the workspace version and lockfile, and confirm CI on Linux, Windows and macOS.
2. Tag the reviewed commit with the matching version, for example `v0.1.0`. Pushing a `v*` tag starts the distribution jobs.
3. Check the GitHub release draft. Verify `sha256sum -c SHA256SUMS` and inspect the three platform archives (each bundling MIT/AGPL texts, `NOTICE`, and `source.tar.gz`) plus the top-level `source.tar.gz`. Rebuild from the source archive using the command in the [license section](README.md#license).
4. Smoke-test the executables, confirm corresponding source and third-party obligations, review the release notes, then publish the draft.
