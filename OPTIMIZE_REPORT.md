# Optimize Report (Rust CLI workspace only)

> **Historical snapshot (2026-12-04):** Measured prior to the `pre-prune` trim and crate split. Since that snapshot, QuickJS codemode, non-target providers (keeping `anthropic`, `openai`, `openai_responses`, `faux`), and MCP HTTP transport were removed (see [SCOPE.md](SCOPE.md)), and `mehh-coding-agent/src/interactive/` + test helpers were split out into `mehh-interactive` and `mehh-test-support` (now 12 workspace crates total). Historical counts and latency numbers below describe the `2026-12-04` tree as measured.

Scope confirmed with the user: the Rust CLI workspace (`crates/*`), not `landing/`. Mode: full audit + safe fixes.

## Summary

Stack: one Rust 2021 workspace of 10 crates, async tokio runtime, reqwest/rustls HTTP, 15 LLM provider adapters, built-in filesystem/search/web tools, crossterm TUI, JSONL session store, optional QuickJS codemode and MCP. No database, no hosted backend, no browser frontend in scope. Release profile already sets `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"` (`Cargo.toml:59-63`).

Baseline (Windows 11, desktop build, debug `mehh.exe` 35,301,888 bytes, 7 runs/median, fresh binary built 2026-12-04 17:47):

| Command | Before medians | After medians | Spread observed |
| --- | --- | --- | --- |
| `mehh --version` | 14.99 / 13.61 ms | 14.07 ms | 13.6-24.1 ms |
| `mehh --list-models` | 38.5 / 30.98 ms | 30.79 ms | 26.3-54.5 ms |
| faux offline prompt | 36.23 / 35.61 ms | 36.9 ms | 7-run medians only |

Debug binary size: 35,301,888 -> 35,301,888 bytes (unchanged at this precision). The command timings are dominated by process startup and are unchanged within noise; the applied fix targets per-event allocation in streaming accumulation, not startup. (Startup numbers below are baseline + noise; the applied change does not affect `--version`/`--list-models`/offline faux output, whose fingerprints are unchanged.)

Machine/tool versions: `DESKTOP-FCLCS0H`, Windows NT 10.0.26200.0, local `cargo` (dev profile), prebuilt debug binary. `cargo check -p mehh-cli` on a warm cache: 15.3 s. Fingerprints are in the comparison section.

Top 3 wins:

1. **Fixed:** `mehh-agent` no longer deep-clones the full accumulated message `content` on every streaming `MessageUpdate` — `crates/mehh-agent/src/agent.rs:419-457` `take()`s `streaming_message` and moves content with `std::mem::take`. Removes an `O(n^2)` per-token copy for plain text/thinking. Output identical.
2. LLM responses are streamed event by event across every provider — `resp.bytes_stream()` at `crates/mehh-ai/src/{anthropic.rs:148,openai.rs:202,openai_responses.rs:181,google.rs:178,azure_openai.rs:331,mistral.rs:455,bedrock.rs:1815}`, incremental SSE parser at `crates/mehh-ai/src/sse.rs:85`, event fan-out at `crates/mehh-ai/src/stream.rs:78`.
3. The TUI redraws only when something changes and only ticks while busy — 80 ms `MissedTickBehavior::Skip` interval gated by `turn_running || background_busy` at `crates/mehh-coding-agent/src/interactive/events/mod.rs:366-367,448`; dirty flags on mouse/path; `Arc<[String]>` reuse for completed transcript lines (`crates/mehh-coding-agent/src/interactive/tests.rs:6637-6671`, `render.rs:1481`).

One safe code fix was applied. (An earlier `Cow` attempt on `render_markdown_incremental` in `mehh-coding-agent` was reviewed, found not to reduce allocation, and reverted; see review note.) The remaining ideas (OpenTelemetry spans, dependency audit tooling, release-binary profiling) need a decision or infrastructure, not a reversible code-level change. `measure.ps1` was added as the repeatable baseline script required by the audit method.

## Scorecard (31 items, CLI-adapted)

| # | Item | Verdict | Evidence | Impact |
| --- | --- | --- | --- | --- |
| 1 | Skeleton loading | N/A | TUI paints a full frame; no remote-owned layout (initial frame at `events/mod.rs:427`) | - |
| 2 | Optimistic UI | N/A | Local edits apply immediately; no server round trip that could be hidden | - |
| 3 | Stream AI responses | Pass | `bytes_stream` in all 7 online adapters (see summary); `sse.rs:85` incremental parser; no full-body buffering | H |
| 4 | WebP/AVIF images | N/A | CLI, no images | - |
| 5 | Lazy-load images | N/A | CLI, no images | - |
| 6 | Remove unused dependencies | Recommend | Not measured: no `cargo-udeps`/`cargo-machete` available offline; adding one needs approval | M |
| 7 | Split JS by page | N/A | No JS bundle | - |
| 8 | Lazy third-party scripts | N/A | No scripts | - |
| 9 | Self-host fonts | N/A | Terminal fonts are user-owned | - |
| 10 | Server/build-time rendering | N/A | No web pages | - |
| 11 | Avoid unnecessary re-renders | Pass | Dirty-flag gating and busy-only tick (`events/mod.rs:366-448,532-540`); `Arc` line reuse (`render.rs:1481`); separate `O(n^2)`->`O(n)` fix in mehh-agent streaming accumulation (`agent.rs:419-457`) | H |
| 12 | Virtualize long lists | Pass | Only visible viewport lines are rendered/held (`render.rs:1480`); no unbounded transcript buffer per frame | M |
| 13 | Debounce search / cancel stale | Pass | `@file` completion is in-memory, TTL + bounded (32) cache, deduplicated `spawn_blocking` warm-up (`file_complete.rs:25-38,274-313,348-370`; warmed at `events/mod.rs:423-424`) | M |
| 14 | Dedupe API calls | Pass | Model discovery refresh uses per-provider staleness timestamps and dedupes the stale list (`events/mod.rs:394-420`) | M |
| 15 | Paginate / cap results | Pass | grep caps: 10 MiB/file, 100 KiB output, 20k files, 5k matches, 50 context (`grep.rs:159-163,265-269`); web tools clamp timeout 1-120 s (`fetch_tool.rs:201-219`) | H |
| 16 | Parallel independent requests | Pass | grep scans bounded parallel waves with early termination (`grep.rs:470-652`); MCP refresh and file-path warm-up run as background tasks (`events/mod.rs:239-246,423-424`) | H |
| 17 | Timeouts on external calls | Pass | request 60 s / stream chunk 120 s (`retry.rs:11-14`), connect 15 s (`retry.rs:79`), OAuth timeouts (`oauth.rs:335-336`), per-attempt search deadlines (`web/router.rs:336,602`) | H |
| 18 | Compression | Pass | reqwest built with `gzip`, `deflate` (`Cargo.toml:26`) | L |
| 19 | CDN for static files | N/A | No static hosting | - |
| 20 | Browser caching headers | N/A | No HTTP server | - |
| 21 | Move slow work off the main path | Pass | `spawn_blocking` for grep/fs walks (`grep.rs:306`, `file_complete.rs:348`); TUI background tasks (`events/mod.rs:357,490`) | H |
| 22 | Fix N+1 queries | N/A | No ORM/database; repeated file reads are batched in grep waves | - |
| 23 | Database indexes | N/A | No database | - |
| 24 | Select only needed columns | N/A | No database | - |
| 25 | Connection pooling / reuse | Pass | shared clients at `retry.rs:72-88`, `mehh-mcp/transport.rs:112-114`, `mehh-mcp/oauth.rs:110-112` | H |
| 26 | Cache rarely-changing data | Pass | file-path walk cache with TTL/LRU (`file_complete.rs:274-313`); BM25 tool index built once and swapped atomically (`tool_search.rs:89-165`); regexes precompiled (`tool_inspection.rs:332-363`, `providers.rs:313-318`) | M |
| 27 | Server/database region proximity | N/A | No owned server or database | - |
| 28 | Load balancing | N/A | Single local CLI process | - |
| 29 | Distributed tracing | Recommend | `tracing` is declared (`Cargo.toml:41`) but there are no `#[instrument]`/`span!` call sites; no OpenTelemetry. Adding it is a dependency + vendor decision, not applied | M |
| 30 | Real-user performance monitoring | N/A | No browser/mobile telemetry surface; no vendor chosen | - |
| 31 | Slow-network/device testing | Recommend | CLI has no browser profile; not measured. Network-bound behavior is bounded by the timeouts in item 17 but was not exercised against a live provider | L |

## Changes made

- `crates/mehh-agent/src/agent.rs` — `MessageUpdate` no longer deep-clones the full accumulated `content` on every event. `st.streaming_message` is `take()`n and accumulated content moved with `std::mem::take(&mut prev.content)` (`agent.rs:419-455`), removing an `O(n^2)` per-token copy; metadata, delta application, and output are unchanged. Added guard test `streaming_message_accumulates_many_deltas_without_losing_content`.
- `measure.ps1` (new, UTF-8 without BOM): 7-run median timing of `--version`, `--list-models`, and a deterministic offline faux prompt, plus SHA-256 fingerprints of each output. Run unchanged before and after changes.

Verification after the edit: `cargo test -p mehh-agent` (46 passed); `cargo test -p mehh-coding-agent --test test_tui_headless_e2e` (10 passed); `cargo test -p mehh-coding-agent` (green); both required clippy guards for `mehh-agent` passed; `cargo build -p mehh-cli` rebuilt the debug binary used for the after measurements. (The `render.rs` `Cow` attempt passed `incremental_streaming_markdown_matches_full_document_render`, then was reverted as not reducing allocation.) Other pre-existing modified files in `git status` belong to other sessions and were left untouched.

## Items needing your decision

1. **Distributed tracing (#29).** Options: keep `tracing` events only (no cost), or add `tracing-opentelemetry` + a collector. Rough cost: new dependencies and an exporter endpoint; affects startup and binary size. Recommend deferring unless you need latency attribution across providers.
2. **Dependency audit tooling (#6).** Options: run `cargo machete`/`cargo-udeps` as a one-off CI step (new dev dependency, CI time), or leave as-is. Not measured here.
3. **Release-binary profiling.** Local release builds are disallowed by `AGENTS.md`; CI produces the release binary. If you want startup/binary-size numbers for the shipped artifact, point me at a CI-produced `mehh.exe` or approve a local release build.

## Remaining recommendations (priority order)

1. Add tracing spans around the provider request/stream path and grep walk if latency attribution is needed (requires decision #1).
2. Run a dependency audit and drop any unused crates (requires decision #2).
3. Profile a long interactive session on a large repository with a CI release binary to validate the 80 ms tick budget under real load.

## Fingerprint comparison

All three fingerprints are identical before and after the fix (verified on the rebuilt binary):

| Output | SHA-256 before | SHA-256 after |
| --- | --- | --- |
| `--version` | `7b8e98f93183acda8a320cf22b68cdd91dd3a69862c2e40380066d655404c5f9` | same |
| `--list-models` | `56ed91ad62010173c4a0bcb1d0e054cd9aee1e1e6f3aafe5d198bc298bc597ee` | same |
| faux prompt | `50b627142e68d71d345949179b5d6bd1eddb0d0bd0e03a37ff1db8b3639c168a` | same |

## What I could not measure or got wrong

- No browser/Lighthouse numbers: the user scoped the audit to the CLI.
- No live provider latency: no API keys were used; the faux provider exercises the agent turn loop but not network I/O. Streaming, timeouts, and pooling were verified statically, not under real network conditions.
- Numbers are from a debug binary on one Windows machine with a warm filesystem cache; 7 runs show meaningful variance (e.g. `--list-models` 26-54 ms), so small differences are noise.
- Compile time (`cargo check -p mehh-cli`, 15.3 s warm) was measured as context but is not part of the 31-item scorecard.
- No CPU/memory profiler was run; claims about hot paths are from code inspection, not sampling. The applied fix removes a provable double deep-clone in source, but its frame-time saving was not sampled with a profiler and is not visible in process-startup medians.
- Remaining `O(n^2)` cloning and per-frame transcript SHA-256 hashing were left alone; see "Correction after verification".
- The 31-item checklist is web-app oriented; 14 items are marked N/A for a terminal CLI. That is a scope statement, not a claim those properties were tested.

## Correction after verification

An earlier note here (and the interim brainstorming summary) said "per-token `AssistantMessage` clones in the provider adapters" were the remaining `O(n^2)`. A line-by-line verification corrects that:

- Per **text/thinking** token, providers do **not** clone accumulated content. `TextDelta`/`ThinkingDelta` carry `delta` + `partial: self.output.metadata_clone()`, where `metadata_clone()` sets `content: Vec::new()`. Verified for anthropic (`anthropic.rs:1320-1324,1342-1346`), openai (`openai.rs:1064-1068,1114-1118`), openai_responses (`openai_responses.rs:910-913`), google (`google.rs:1209-1212`), mistral (`mistral.rs:889-892`), bedrock (`bedrock.rs:1106-1109`); `metadata_clone` at `types.rs:298-310`. Full `partial` clones in providers are on boundary events (`Start`/`End`, e.g. `anthropic.rs:1181,1205,1230,1293,1474,1488,1518`) and on `ToolCallDelta`.
- The `O(n^2)` still exists, but **not** as a full provider clone per text token. Actual sites:
  - `mehh-agent` rebuilds `streaming_message` on **every** `MessageUpdate` by cloning the full accumulated `content`: `crates/mehh-agent/src/agent.rs:424-425` (`updated.content = prev.content.clone()`), then applying the delta (`agent.rs:426-450`). `O(n^2)` for plain text and thinking.
  - `mehh-agent` re-clones `partial` per event at `crates/mehh-agent/src/agent_loop.rs:625`, and clones each `event` per listener at `crates/mehh-agent/src/agent.rs:477`.
  - `ToolCallDelta` provider full clone per chunk: `anthropic.rs:1387-1391`, `openai.rs:1290-1294`, `openai_responses.rs:939-942,974-977`, `google.rs:1291-1295`, `mistral.rs:848-851`, `bedrock.rs:1163-1166`; anthropic also `args.clone()` at `anthropic.rs:1384`. Consumers can read full `partial` (e.g. `mistral.rs:1809`).
- Recommendation #1 stands in effect (reduce `O(n^2)` cloning, keep behavior) but the change point is mehh-agent's per-event rebuild + event fan-out (and provider `ToolCallDelta`), **not** "stop provider sending `partial`." Provider already sends metadata-only `partial` for text/thinking.
