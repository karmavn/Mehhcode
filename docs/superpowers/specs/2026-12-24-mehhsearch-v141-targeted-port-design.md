# Mehhsearch: targeted port from RustXNG v1.4.1

Date: 2026-12-24
Status: proposed (approach 1 chosen by owner; awaiting design approval)

## Intent and why

`crates/mehh-search` is a trimmed, rebranded, hardened in-process fork of RustXNG `v0.70.1`. Upstream is now `v1.4.1` (100 commits, ≥300 changed files), including a new offline official-documentation engine (`doc_catalog`), rank/result quality fixes, and gentler 429 backoff. The owner wants the useful search-quality updates without losing Mehhcode's embedded hardening or taking on a full fork rebase.

## Goals

- Add the `doc_catalog` engine so `web_search` can return exact official documentation pages by title for cataloged projects, with no extra network egress.
- Port the self-contained upstream rank fixes (`339af4a`, `77bb1d6`) and gentler 429 handling (`bab63b9`).
- Keep every Mehhcode-specific patch and public API intact, especially `DestinationPolicy`/`DestinationPolicySlot`, `trust_engine_hosts`, `MEHHSEARCH_SETTINGS_PATH`, the no-op `localindex` stub, and the pruned engine set.

## Non-goals / anti-goals

- No full core sync to v1.4.1 (v1.0.0 hardening, content-extraction rewrite, zero-copy cache, index v4, HTTP/MCP server, crawler, SDKs, deploy kit).
- No API-key engines (`context_dev`, `tinysearch`) and no `egov_laws`.
- No changes to `crates/mehh-tools/src/web/` adapter, no edits to unrelated dirty files in the working tree.

## Constraints

- License: `mehh-search` and newly copied upstream files remain AGPL-3.0-or-later (existing `LICENSE`/`NOTICE` cover upstream attribution).
- `crates/mehh-search/Cargo.toml` keeps `edition = 2024`, `rust-version = 1.89`, `default = []`. `flate2` is already in the workspace `Cargo.lock`; adding it as a direct dep needs no new crate download.
- All embedded `settings*.toml` stay pruned to the kept engine set; new engine must pass `Settings::validate()` (unique shortcuts, known engine ids).
- Verification uses `cargo check -p mehh-search`, `cargo clippy --no-deps -p mehh-search`, `cargo test -p mehh-search --lib` (plus `cargo check -p mehh-tools` to confirm adapter API compatibility), with a temp target dir to avoid touching locked artifacts.

## Approaches considered

1. **Targeted port (chosen):** copy `doc_catalog` + cherry-pick three self-contained upstream commits. Small, low conflict risk, preserves all Mehhcode hardening; leaves the core at 0.70.1.
2. **Full rebase to v1.4.1:** replace 56 diverged core files and re-apply Mehhcode's 27-file patch set. Catches up completely on security/perf but is a multi-day, high-conflict effort.
3. **Targeted port now + patch ledger for a later rebase:** same as (1) plus documenting the 27-file patch set; deferred, no extra benefit for this task.

## Design (approach 1)

1. **Engine port (from `v1.4.1`):**
   - Copy `src/engines/doc_catalog.rs` and `data/doc-catalog.tsv.gz` (1.6 MB embedded catalog) into `crates/mehh-search/`.
   - Add `flate2 = "1"` to `crates/mehh-search/Cargo.toml`.
   - Register `pub mod doc_catalog;` and `"doc_catalog" => doc_catalog::DocCatalog::from_config(config)?` in `src/engines/mod.rs`.
   - Add the `[[engines]]` entry (`name = "doc catalog"`, `engine = "doc_catalog"`, `shortcut = "docs"`, `categories = ["general", "it"]`, `weight = 2.0`) to embedded `settings.toml` (and `settings.clean.toml` / `settings.full.toml` only where kept-engine entries are maintained).
   - Required APIs (`ResultBuilder`, `Engine::is_offline`, `Query`, `EngineConfig`) already exist in the local fork; no core changes needed for the engine itself.
2. **Upstream `339af4a` + `77bb1d6` (rank/result quality):** apply the `results/rank.rs` (+256/-5 net) and `results/mod.rs` (+3) changes; local has only a 1-line rebrand diff in `rank.rs`, so these apply cleanly. Update the quality snapshot fixture only if a carried test requires it.
3. **Upstream `bab63b9` (429 + offline engine handling):**
   - `settings.toml`: `SearxEngineTooManyRequests = 300` → `60`; `src/settings.rs` default insert `300` → `60`; add `wikidata.org`/`wikipedia.org` = 200 to `host_spacing_overrides`.
   - `src/engine/state.rs`: add `RATE_LIMIT_CEILING_SECONDS = 7_200` and the `TooManyRequests` bounded-backoff branch + its test expectation update.
   - `src/aggregator.rs`: the 2-line offline-engine success-count and check_quality bypass (needed so a local-miss `doc_catalog` does not trigger remote decoy detection or unnecessary resting).
4. **Tests (behavior, TDD where practical):**
   - Add a local test proving `doc_catalog` answers a cataloged project query offline and returns official doc URLs, plus that an unknown/generic query returns no items.
   - Add a test proving repeated 429s back off via the capped ladder (adapted from `bab63b9`).
   - Run `cargo check`/`clippy`/`test -p mehh-search` and `cargo check -p mehh-tools`; confirm `web_search` tool contract unchanged.

## What's left to the builder

- Execute the ordered units above with verification after each, keep changes confined to `crates/mehh-search` (and `Cargo.lock` only if needed), and report an action log.
