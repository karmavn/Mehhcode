# Mehhsearch Rebrand + In-Process Integration Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace Mehhcode's 7-provider web backend with the owner's Mehhsearch engine (rebranded from rustxng 0.70.1), integrated in-process as workspace crate `crates/mehh-search`, carrying the search-quality core, the fetch path (incl. JS rendering), and the research pipeline — and nothing else.

**Architecture:** Selectively copy the vendored engine's needed modules into `crates/mehh-search` (pruned engines; no web server/MCP/crawler/real local-index/binaries), rebrand `rustxng` → `mehhsearch` (package `mehh-search`, lib `mehhsearch`), member `default` features empty. Harden the fork where Mehhcode's invariants require it (async destination-policy hook with manual redirects in the network funnel, engine-host DNS trust switchable off, research executor policy check, format-aware fetch helpers, feature-off stubs for dropped-module references). A thin adapter in `crates/mehh-tools/src/web/` lazily builds `Searcher` inside the existing `LazyWebRuntime` and backs `web_search`, `web_fetch`, and the new `web_research` tool. Legacy providers deleted only after all tools run on the new backend. (v7 — owner kept research+evidence and JS rendering, cut three plugins; local index/crawler remain cut. Incorporates Lead Astra rounds 1–3 plus four read-only subagent codebase audits; team review cap is 3 rounds, so remaining verification happens at implementation gates.)

**Tech Stack:** Rust 2021 workspace (root) + edition 2024 crate (`mehh-search`, rust 1.89; installed 1.99.1), tokio, reqwest 0.12, serde/serde_json, tiktoken (research budgets).

**Spec:** `docs/superpowers/specs/2026-12-18-mehhsearch-rebrand-integration-design.md`

## Global Constraints

- Working tree has uncommitted changes in
  `crates/mehh-tools/src/web/native/{mod,rank,sources}.rs`, `router.rs`,
  `search_tool.rs`, root `Cargo.toml`, plus untracked `vendor/`. Task 1
  must not silently discard them: owner commits or drops them first.
- `vendor/` deleted (with root workspace `exclude` line) in Task 1,
  same commit where the in-tree copy passes the full gate. Untracked =
  unrecoverable, hence the gate.
- **Trimmed scope (owner decision).** Kept: search core (`aggregator`,
  `engine/`, pruned `engines/`, `network`, `settings`, `query`,
  `results/`, `cache`, `metrics`, `quality`, `categories`, `locales`,
  `robots`, `external_bangs`, `official`, `plugins/` **minus**
  `tor_check`/`ahmia_filter`/`infinite_scroll` (owner decision: cut —
  unrelated egress/UI features; PluginManager + `unit_converter`
  stay), `answerers/` (kept per owner decision; weather egress flows
  through the Network funnel, so Task 2's destination policy covers
  it), `version`, `budget`, plus `src/data/external_bangs.tsv` (embedded by
  `include_str!`, `external_bangs.rs:14`)); fetch path
  (`fetch/{direct,cache,pdf,language,render}`, `src/content.rs`,
  `content/`); research pipeline (`research/`, `evidence/`, plus
  `deep_research.rs` only if kept code references it). Dropped:
  `web/`, `mcp/`, `crawler/`, `crawl.rs`, real `localindex/`
  (no-op stub module instead), `client.rs`, `extract.rs`, `probe.rs`,
  `diagnostics.rs`, `update.rs`, `autocomplete.rs`, fetch `deepseek`
  backend, `main.rs`, `src/bin/*`, `static/`, `templates/`, upstream
  bench/docs/sdk/fuzz/tools/examples. Cross-references into dropped
  modules get minimal feature-off stubs (empty/no-op), marked
  `// trimmed for Mehhcode embedded use`.
- **Engine pruning rule:** kept engine files = engines **not** marked
  `disabled = true` in upstream `settings.toml` (~35 of 273; 238
  disabled), plus `engines/core.rs` and files kept engines reference.
  Integrated `settings*.toml` are generated pruned copies;
  `engines/mod.rs` pruned to match. Record final
  recursive source line count in the Task 1 commit.
- **Renderer rule:** `fetch/render` is kept wired as upstream
  (`Searcher::new` already calls `with_renderer(page_renderer_command, ..)`,
  `aggregator.rs:584-587`). The command comes **only** from the
  operator's Mehhsearch settings file; no tool parameter can set it.
  Embedded profile default is empty (off) unless the operator's
  override file sets it.
- Package identity: `[package] name = "mehh-search"`,
  `[lib] name = "mehhsearch"`, no bins, upstream `readme` key dropped,
  member `[profile.release]` removed, member `default = []`.
  Dep in `mehh-tools`:
  `mehh-search = { path = "../mehh-search", default-features = false }`;
  root `Cargo.lock` updates committed in Tasks 1 and 2. The stale
  vendor comment at root `Cargo.toml:3-5` is removed with the exclude.
- **Dependency diet:** drop deps unreferenced by kept code (expected
  drops: `askama`, `rmcp`, `tantivy`+`tantivy-fst`, `tower-http`,
  `self-replace`, `semver`, `hyper-util` once proxy machinery is
  removed in Task 2). Known retained-code dependencies with explicit
  dispositions (Task 1): `axum` → dev-only **after** replacing
  production `axum::http::Uri` uses in `network.rs:119,261` with
  `reqwest::Url`; `rmcp::schemars` imports in kept modules
  (`budget.rs:4`, `query.rs:21`, `settings.rs:686`, `evidence/mod.rs:21`,
  `results/rank.rs:15`, `research/{mod,budget}.rs`) → direct
  `schemars` dependency (kept); `crate::mcp::PayloadTokenizer`
  (`research/mod.rs:31`, `research/budget.rs:15`) → import from
  `crate::budget::PayloadTokenizer` (`budget.rs:19`). `tiktoken`
  **stays** (research budgets). The upstream `db-engines` feature and
  the database-backed engine implementations are removed. Verify
  per-dep by `rg` over the kept tree; record the final list in
  Task 1's commit.
- Tool contracts: `web_search {query, max_results}` (default 10, max 25);
  `web_fetch {url, format=markdown|text|html, timeout?, intent?,
  section?, lines?}` with `query`→`intent`, `heading`→`section`
  aliases, canonical wins; **new** `web_research {query, max_sources?,
  max_queries?}` (read-only; available whenever `web_search` is;
  whole-run budgets from engine research settings). Spill/cache/slicing
  unchanged for search/fetch; research output is a capped markdown
  evidence report.
- Policy invariants (non-regressible):
  - Fetch: initial URL checked before delegation; `allow_private_urls`
    → local per-hop path; else engine public path (engine-internal
    redirect hops public-only-validated by engine — documented gap).
  - Search: production **public-only** engine destinations regardless
    of `allow_private_urls` (parity `mod.rs:355-376`, test `mod.rs:423`).
    Every outgoing request — initial, redirect, cache reuse — passes
    destination policy fail-closed. `trust_engine_hosts=false` embedded.
    Embedded transport is direct-only: no configured/system/env proxy
    routing (proxy machinery removed in the fork, Task 2).
  - Research: same destination policy for engine calls; the fork's
    research executor additionally consults the policy before fetching
    each source page — denied sources are skipped, never fetched.
    After that pre-fetch check, source fetches follow fetcher-internal
    redirects under the same documented gap as public `web_fetch`.
  - Embedded settings hardening: index paths cleared,
    `official_sites=false`, `embedding_url=""`, `fetch.provider=Direct`,
    `trust_engine_hosts=false`, funnel-bypassing engines disabled.
- Settings compat: legacy provider strings are serde aliases of the
  single `Mehhsearch` variant → serialize `"mehhsearch"`;
  `"disabled"` unchanged. `fetchFallback` field is **deleted** from
  `WebSettings` and `WebConfig` (serde ignores the unknown key on
  load; canonical saves drop it). Escalation ranks: `Disabled=0`,
  `Mehhsearch=1` (pinned); absent defaults to `Mehhsearch` (rank 1);
  full matrix pinned in Task 6 Step 2.
- Lazy startup: `Searcher` (+ research backend) built only inside
  `LazyWebRuntime::get()` → `WebRuntime::try_new(...)` (+ `for_tests`).
- Checks: `cargo check|clippy --no-deps -p <crate>`,
  `cargo test -p <crate> --lib|--test <file>`. Locked `mehh.exe` →
  unique `--target-dir "$env:TEMP\<dir>"`. Guardrails via Cargo.
  CI budgets: build 30 min, deny 10 min.
- Build-time expectation: engine compiles once on cold builds;
  afterwards Cargo caches it.
- **Compile economy (owner decision):** red+green are **merged per
  task** — write tests and implementation together, then run the
  task's verification compile/test **once** at its gate step. No
  standalone red runs (Rust incremental compile of the test harness
  is the cost being avoided; the gate run is the safety net). Sole
  exception: Task 1 Step 2's package-absent check, which fails
  instantly with no compilation. The expensive isolated-target
  `--bin mehh` runs stay at task gates only (cold rebuilds).
- **Deferred optimizations (explicit backlog, not silently dropped):**
  per-engine progress streaming (needs an event callback forked into
  `aggregator` engine completion — v1 ships coarse progress);
  optional `web_search` params the engine already supports
  (`time_range`, `language`, `include_domains`/`exclude_domains`,
  `explain` score breakdown) — add when a caller needs them;
  `include_raw_content` fused search+fetch (token-heavy, skip).
  Cache layering decision: keep **both** caches — adapter fetch cache
  (32 entries / 16 MiB / 1h, `fetch_tool.rs:104-107`, required for
  section/lines re-slicing without refetch) and engine page cache
  (16 MiB / settings TTL) — ceilings are bounded; revisit only if
  memory measurements in Task 7 show pressure.

## Review Focus

- **Legacy `settings.json`:** loads, canonical round-trip, escalation pinned — Task 6.
- **Search to disallowed endpoint** (denied / allowlist-excluded /
  warm-cache flip / allowed→denied redirect): zero requests — Tasks 2–3.
- **Production search to loopback** with `allow_private_urls=true`: blocked — Task 2.
- **Research fetch of a denied source page:** skipped, zero hits — Task 2/5.
- **Renderer command injection:** tool params cannot set/alter
  `page_renderer_command` (schema has no such field; value flows only
  from operator settings) — Task 5 schema test.
- **Fetch routing/aliases/spill-mime + public→private redirect:** Task 4.
- **Error taxonomy** (total / genuine-empty / bang / partial): Task 2.
- **Trim correctness:** pruned tree compiles; no dropped-feature path
  reachable; settings↔engine files cross-check both ways — Task 1.
- **`--exclude-tools`** incl. `web_research`: nothing built — Tasks 2/5.

---

### Task 1: Selective copy + rebrand + prune + guardrail/deny wiring, delete vendor

**Files:**
- Create: `crates/mehh-search/**` — kept modules only (Global
  Constraints), incl. stub `src/localindex.rs` (no-op handles → None;
  `Hit`/`Page` types + `MAX_SEARCH_WINDOW` as referenced by
  `aggregator.rs:14,388`; trimmed-marked; aggregator-internal tests
  exercising real index answers are removed with a comment),
  `tests/fixtures/**`, and carried tests (`redirect_policy.rs`,
  `agent_integration_v070.rs`, research tests) **trimmed to kept APIs**
  (delete `web::router`/MCP-server cases; keep Searcher/PageReader/
  research cases; record removals)
- Modify: root `Cargo.toml`/`Cargo.lock`, `deny.toml`,
  `crates/mehh-cli/tests/workspace_guardrails.rs`
- Delete: whole `vendor/` tree

**Interfaces:** package `mehh-search` / lib `mehhsearch` exposing
`Searcher`, `SearchRequest`, `SearchResponse`, `Settings`, `Profile`,
`PageReader`, `research::*`, `version_string` (`Mehhsearch…`). No bins.

- [ ] **Step 1: Dirty-tree disposition** (owner commit-or-drop) in commit message.
- [ ] **Step 2: Failing check:** `cargo check -p mehh-search` → FAIL (absent).
- [ ] **Step 3: Selective copy + prune generation:** copy kept paths
  **including `src/data/external_bangs.tsv`** and `src/content.rs`.
  Generate the kept-engine set from the factory mapping: enabled
  configuration **names** in `settings.toml` (no `disabled = true`)
  → match arms in `engines/mod.rs` (e.g. three Wikipedia identifiers →
  one `wikipedia.rs`; expected ≈35 names / 26 identifiers / 24 files —
  builder records the actual generated lists). `engines/core.rs` is
  the disabled CORE adapter, **not** shared infrastructure — dropped
  unless CORE is enabled. PubMed is already disabled upstream, so its
  private client disappears with pruning. Copy only mapped files;
  prune `engines/mod.rs` + generate pruned `settings*.toml` (Full by
  configuration name; Clean explicitly zero engines). Write
  `localindex` stub (`open_index_at` always `Ok(None)` in aggregator;
  remove `with_local_index` helper + write-dependent tests, keep
  no-index routing tests); stub `fetch/mod.rs` `from_settings` →
  always `None` (Direct, deepseek dropped; delete DeepSeek tests at
  `fetch/mod.rs:124` area) — `render` wiring stays real. Replace
  `rmcp::schemars` imports with direct `schemars` and
  `crate::mcp::PayloadTokenizer` with `crate::budget::PayloadTokenizer`
  in kept files. Do not copy `plugins/tor_check.rs`,
  `plugins/ahmia_filter.rs`, `plugins/infinite_scroll.rs`; unregister
  them in PluginManager construction (`plugins/{mod,builtin}.rs`) and
  remove their settings entries (infinite_scroll is already `false`
  upstream). Trim `lib.rs` pub mods to kept set (+ stub); trim
  carried tests; replace `settings.rs` tests expecting pruned engines
  (`:2389-2409`, `:2958-2974`, `:3107-3110` areas) with assertions over
  the kept set. PDF extractor tests: gate on `pdftotext` presence
  (absent on this machine — `where.exe pdftotext` finds nothing;
  missing-extractor error behavior test stays deterministic).
- [ ] **Step 4: Rebrand (case-insensitive):** `rg -i -l 'rustxng'
  crates/mehh-search` → Cargo metadata, `src/**`, carried tests,
  settings instance name, `templates` gone with web. Exempt:
  `LICENSE`/`NOTICE`. Settings env prefer `MEHHSEARCH_SETTINGS_PATH`
  (keep `SEARXNG_SETTINGS_PATH` alias). Drop `readme` key.
- [ ] **Step 5: Cargo diet + identity** per Global Constraints:
  replace production `axum::http::Uri` (`network.rs:119,261`) with
  `reqwest::Url` so `axum` can move to dev-dependencies; add direct
  `schemars`; remove `db-engines` feature + DB engine implementations;
  drop other unreferenced deps; `tiktoken` kept for research.
  Explicitly: add `"crates/mehh-search"` to the root `[workspace]`
  `members` list (explicit list, not a glob — the guardrail parser
  asserts members == dirs == layer keys); retain
  `license = "AGPL-3.0-or-later"` in the member manifest (never
  inherit workspace MIT); **do not copy `build.rs`** (dead: only sets
  an env var for the dropped `update.rs`). Carry
  upstream's member-local `[lints.clippy]` table verbatim
  (`collapsible_if = "allow"`, `manual_is_multiple_of = "allow"` with
  rationale comments — member-local allows are compatible with the
  no-inheritance exemption in Step 6; without them CI clippy
  `-D warnings` fails on exactly those two lints).
- [ ] **Step 6: Guardrail inventory — run first, fix per class:**
  `cargo test -p mehh-cli --test workspace_guardrails --test anti_drift_guardrails`
  (both suites from the start — the stop hook requires all three
  suites after prod edits, and anti-drift scans the new tree immediately):
  layer registration (`mehh-search`: no mehh deps; add to `mehh-tools`
  allowed set); lint-inheritance exemption needs **two** distinct
  skips, do not conflate them: (a) in
  `all_workspace_crates_enable_guardrail_lints`
  (`workspace_guardrails.rs:1455-1471` iterates crate *directories*
  and asserts `[lints] workspace = true`) skip the `mehh-search`
  entry — a file-collector skip has zero effect there (never
  crate-level `#![allow(...)]` — the lint-silencing guard forbids it,
  and inheriting workspace lints breaks on upstream `unwrap` density);
  (b) in the shared collector `collect_crate_production_rs_files`
  (`:1353`) skip `crates/mehh-search/**` paths for the file-scan
  guards (stdout, emoji, BOM-strip, HTTP constructors, unsafe,
  lint-silencing) — the many independent test loops funnel through
  it; patching one loop is not sufficient. Replacement checks that
  still apply to the crate: layer registration, license allowlist,
  member-local `[lints.clippy]` table (Step 5), and the Task 1 gate
  test suites actually running. Separate inventory: the recursive
  BOM-bytes scan (`:1475`, not collector-based) — verify copied files
  carry no UTF-8 BOM bytes and strip any that do. `build.rs` is
  **dropped** (it only sets an env var for the dropped `update.rs`),
  so no stdout allowlist entry is needed. Apply the same
  `crates/mehh-search` prefix skip in anti-drift's own collector
  (`collect_crate_rs_files`, `anti_drift_guardrails.rs:56-83`) or
  prove zero hits at the gate and record which; the two collectors
  are independent functions.
  Also inventory before fixing: `unsafe` confinement (grep kept tree —
  expected string-literal-only hits), lint-silencing `#[allow(...)]`
  sites in kept code (fix or justify per site). Run **both**
  `workspace_guardrails` and `anti_drift_guardrails` at the Task 1 gate
  (anti-drift scans the new tree immediately).
- [ ] **Step 6b: CI exposure starts now:** workspace CI
  (`cargo test --locked --workspace`) runs `mehh-search` tests from
  this task onward on ubuntu/windows/macos — add the Poppler install
  steps (apt / `brew install poppler` / choco+PATH, per-OS conditional
  `runner.os` steps in `ci.yml`, brew-only in `macos.yml`, respecting
  the no-cargo-in-multiline-run guard) and check timeout budgets in
  **this** task, not Task 7; PDF tests stay presence-gated until the
  step lands.
- [ ] **Step 7: cargo-deny:** `cargo deny check advisories licenses bans sources`
  — licenses only per resolved trimmed tree (expected `AGPL-3.0-or-later`,
  `MPL-2.0`, `CC0-1.0`, `BSD-2-Clause` if present); advisories → update
  or scoped-justified ignore verified against advisory text; unresolved
  → stop and report.
- [ ] **Step 8: Deletion gate:** check + `--lib` tests + carried tests +
  guardrails (**both** suites) + cargo-deny green;
  `crates/mehh-search/LICENSE` and `NOTICE` present (assert — AGPL code
  must never ship without its license text);
  `rg 'rustxng::' crates/mehh-search` clean;
  `rg -i 'rustxng' crates/mehh-search --glob '!LICENSE' --glob '!NOTICE'` clean
  (path-scoped — an unscoped sweep matches the vendor tree itself and
  can never pass before deletion);
  `rg -w 'tor_check|ahmia_filter|infinite_scroll' crates/mehh-search/src`
  no hits;
  settings↔files cross-check both ways; factory test asserting exact
  enabled configuration names and `registry.failed()` empty
  (`engine/mod.rs:481` silently skips missing impls — the assert
  catches pruning mistakes); record recursive line count
  (`fd -e rs . crates/mehh-search/src | xargs wc -l`) + final dep list.
- [ ] **Step 9: Delete `vendor/`**; commit
  `feat(mehh-search): trimmed rebranded Mehhsearch core in-tree; remove vendor copy`.

### Task 2: Engine policy hook + settings hardening + search/research backends

**Files:**
- Modify: `crates/mehh-search/src/network.rs` (funnel manual redirects,
  pre-cache policy), `src/settings.rs` (`Outgoing` hook slot,
  `search.trust_engine_hosts`), `src/fetch/direct.rs` (resolver flag),
  `src/research/executor.rs` (pre-fetch policy check),
  `crates/mehh-search/tests/agent_integration_v070.rs` (hook/deep-pages/
  research-policy tests)
- Create: `crates/mehh-tools/src/web/backend.rs` (declare mod first)
- Modify: `web/mod.rs` (`WebRuntime` in `try_new` **and**
  `for_tests`/`for_tests_with_backend`/`for_tests_with_research`),
  `web/types.rs` (move `ProgressFn`; `SearchHit` stays),
  `crates/mehh-tools/Cargo.toml` (path dep)

**Interfaces:**
- Engine hook (`network.rs`):
  ```rust
  pub trait DestinationPolicy: Send + Sync {
      fn check<'a>(&'a self, url: &'a reqwest::Url, is_redirect: bool)
          -> futures::future::BoxFuture<'a, Result<(), String>>;
  }
  #[derive(Clone)]
  pub struct DestinationPolicySlot(Arc<dyn DestinationPolicy>);
  impl DestinationPolicySlot {
      pub fn new(p: Arc<dyn DestinationPolicy>) -> Self;
      pub async fn check(&self, url: &reqwest::Url, is_redirect: bool) -> Result<(), String>;
  }
  impl std::fmt::Debug for DestinationPolicySlot { /* redacted: prints "DestinationPolicySlot(..)" */ }
  // Outgoing: #[serde(skip)] pub destination_policy: Option<DestinationPolicySlot>
  // (manual Debug — a derived Debug cannot compile on Arc<dyn ..> without a Debug bound)
  ```
  Funnel: policy before cache return and before send; auto-redirects
  off, manual follow ≤ `outgoing.max_redirects` keeping sync
  `redirect_allowed()` (`network.rs:216-240`) + async policy per hop
  (initial→`check_url`, hop→`check_redirect_url`), preserving method/
  body semantics (303→GET, 307/308 resend), stripping sensitive
  headers cross-origin, under the request's original deadline.
  Cache: `CachedResponse` (`cache.rs:15`) gains
  `redirect_chain: Vec<String>`; on **both** cache-hit paths and on
  304 revalidation the stored chain is rechecked (first hop
  `check_url`, rest `check_redirect_url`) — a newly denied
  intermediate hop fails the hit instead of serving it.
  Direct-only transport: remove proxy routing from the funnel
  (`client_for` proxy branches + system-proxy intercept,
  `network.rs:455-505` builds clients with resolver `None` — that
  bypass is deleted); adapter also clears `outgoing.proxies` and every
  per-engine `proxy` so no configured/ambient proxy route survives.
  Every funnel client uses the validating resolver (empty trusted-host
  list when `trust_engine_hosts=false`).
- Research executor: remove depth-3 site mapping (`extract::map_site_with_deadline`,
  `executor.rs:496`) and structured-record extraction
  (`extract::records_from_document`, `:941`); keep the pure helpers
  the executor actually needs — `crawl::same_origin`, `normalize_url`,
  meta/header directives, `crawlable_links_limited` — moved into a
  small `research::links` module with identical semantics (no empty
  stubs: normalization feeds dedupe). Before fetching each source
  page, consult `settings.outgoing.destination_policy` if set
  (`check(url,false)`; meta-refresh follow-ups `check(url,true)`):
  denied candidates go into an explicit denied set excluded from
  selection, `finish` re-admission (`executor.rs:638-675`), evidence
  and source counts; snippets from failed reads of *allowed* sources
  unchanged. Skip notes are sanitized (host only) in report warnings.
- `search.trust_engine_hosts` default true upstream; adapter sets false.
- Adapter policy: production = `check_url_host_policy(PublicOnly)` +
  live checker fail-closed; cfg(test)-only AllowPrivate variant.
  Dispatch split (pinned): `is_redirect=false` →
  `UrlPolicyChecker::check_url` semantics (Deny blocks, AskBefore
  passes without prompt); `is_redirect=true` →
  `check_redirect_url` semantics (Deny + RequireApproval fail
  closed). This split is what makes research AskBefore sources pass
  while Approve-mode redirects fail.
- Settings hardening at construction: index paths "", `official_sites=false`,
  `embedding_url=""`, `fetch.provider=Direct`, `trust_engine_hosts=false`,
  `raw_content_max_bytes=5MiB`, `deep_pages=2`, `cache.backend="memory"`
  (forced — no Redis/Valkey TCP from `aggregator.rs:571-579`),
  `page_renderer_fallback=Static`, proxies cleared (above), research
  LLM disabled (`ResearchSettings.enabled=false` + clear
  `base_url`/`api_key`/`model`, `settings.rs:124-135` — planner client
  at `research/planner.rs:32` never constructed); disable
  funnel-bypassing engines from `rg -l 'Client::builder' src/engines/`
  inventory (recorded; PubMed already pruned as disabled-upstream).
- Backends (`backend.rs`):
  ```rust
  pub struct BackendOutcome { pub hits: Vec<SearchHit>, pub unresponsive: Vec<String>,
      pub answers: Vec<String>, pub corrections: Vec<String> }
  #[async_trait] pub trait SearchBackend: Send + Sync {
      async fn search(&self, query: &str, max_results: usize, timeout: Duration,
          cancel: &CancellationToken, progress: &ProgressFn) -> Result<BackendOutcome, String>; }
  pub struct ResearchOutcome { pub markdown: String, pub source_count: usize }
  // markdown is the RAW report (warnings already rendered inside it);
  // formatting/spill/details happen exactly once, in the Task 5 tool.
  #[async_trait] pub trait ResearchBackend: Send + Sync {
      async fn research(&self, query: &str, max_sources: usize, max_queries: usize,
          timeout: Duration, cancel: &CancellationToken, progress: &ProgressFn)
          -> Result<ResearchOutcome, String>; }
  pub fn classify_response(resp: &SearchResponse) -> Result<BackendOutcome, String>
  pub fn dedupe_truncate(hits: Vec<SearchHit>, max: usize) -> Vec<SearchHit>
  ```
  classify: `error=Some`→Err; `attempted(resp.engines.len())==0`→Err
  (incl. bang redirect-only `aggregator.rs:1013-1022`); all unresponsive
  →Err; ≥1 success no hits →Ok empty; else Ok(deduped).
  `answers`/`corrections` from `SearchResponse` are carried through
  untouched (answerers + unit_converter output must not be dropped).
  Progress during research: bridge the executor's `EventSink` to the
  tool `ProgressFn`, emitting stage transitions only (bounded —
  no per-event flood); search progress stays the two coarse messages
  in this pass (per-engine streaming is backlog, below).
  Search memo + single-flight (port of router behavior into the
  backend wrapper, `router.rs:19-22,588-668,989-1020`): keyed by
  normalized query + max_results, 15-min TTL, ≤128 entries, concurrent
  identical calls coalesce to one engine search; memo stores the whole
  `BackendOutcome` (hits+answers+corrections+unresponsive) and never
  caches empty-result outcomes (router deliberately skipped empties);
  memo-hit policy revalidation = the per-call tool-level sandbox
  pre-check (explicit-off) already in `web_search` execute — no
  additional per-hit destination recheck in v1; follower cancel
  returns `Err` immediately without cancelling the shared leader,
  leader cancel propagates to followers. The search future itself is
  wrapped in `tokio::select!` against the caller's cancel token and
  the timeout deadline (`Searcher::search` takes no token;
  `timeout_limit` is per-engine only). Memo-hit progress is silent
  (no message), matching router behavior. Progress strings are exact:
  `Searching via Mehhsearch…`, then
  `Found N result(s) via Mehhsearch`; callers with no event sink pass
  a no-op `ProgressFn`.
  ResearchBackend impl: call the engine research entry
  (`research/executor.rs:62-70` public run fn; no `deep_research.rs`
  dependency) with explicit request settings — evidence **enabled**
  (defaults at depth 1 disable it, `research/mod.rs:202`), depth
  chosen by builder as the shallowest evidence-producing depth that
  needs no site mapping, token cap 16_000 enforced via the research
  budget fitter, sources = clamp(tool,1..=20, default 8), queries =
  clamp(tool,1..=8, default 5); acquire `searcher.research_slots`
  permit (`aggregator.rs:329`, mirror `research_api.rs:67`) **waiting**
  up to the deadline instead of instant-busy `Err` (tool runs
  Parallel; instant busy would make concurrent research calls
  spuriously fail); bridge `CancellationToken` → research
  `CancelHandle` via a spawned watcher that records *which* fired:
  agent/user cancel → `Err` abort; deadline expiry → `Ok` partial
  when ≥1 source gathered, else `Err`; deadline = min(engine
  research timeout, caller timeout param fed from
  `effective_timeout_seconds()`). Render markdown report (query,
  findings with quoted sources+URLs, sanitized warnings inside the
  markdown), returned unformatted — the Task 5 tool runs it through
  `format_fetch_content_with_options_async` exactly once (intent/
  section/lines none, `allow_intent_extract=false`) and builds
  details from the returned `FormattedOutput`, so a long report never
  sits inline in history and bytes are never double-counted.

- [ ] **Step 1: Tests first** — engine: deny→0 hits; allowed→302→denied
  →0 hits+Err; warm-cache→flip→0 requests+Err; warm cache→intermediate
  hop newly denied→Err with 0 new requests (both cache-hit paths +
  304 revalidation case); proxy: `HTTP_PROXY` env pointing at loopback
  counter → counter stays 0 and search still works direct (set
  `HTTP_PROXY`, `http_proxy`, and `ALL_PROXY` — reqwest honors all;
  env mutation must use a `static ENV_LOCK: std::sync::OnceLock<std::sync::Mutex<()>>`
  acquired before `set_var` and restored after — the
  `test_env_mutations_use_guarded_helpers` finder requires a
  `*_LOCK`-named token in the test fn and scans `tests/` too);
  per-engine proxy config cleared; deep-pages: pagination-capable fake engine
  (Wikipedia-style, honors `pageno`; **not** Mwmbl which ignores it) →
  distinct page-2 hits present, `deep_pages=2` = two extra pages,
  truncation to max_results asserted; research: denied source host
  skipped, 0 hits, no denied citation in report, one allowed source
  fetched (pattern `research_v070.rs:280-305`); renderer-resource
  denied case lives in Task 4.
  Backend: classify table; dedupe; production loopback regression
  (parity `mod.rs:423`); lazy-construction test.
- [ ] **Step 2: Implement together with the Step 1 tests** (merged
  red+green — no separate red run; the Step 4 verify is the single compile).
- [ ] **Step 3: Implement** hook/funnel/resolver/executor-check/
  hardening/backends/memo wrapper; settings override path explicit
  (`MEHHSEARCH_SETTINGS_PATH` or legacy alias → `load_profile`).
  Failure isolation + runtime representation (defined once here):
  `WebRuntime { config, local_fetch_client, search_backend,
  research_backend, page_reader: Option<PageReader> }`. `try_new`
  builds the local client unconditionally, then loads settings:
  settings **load** failure → `try_new` Err (all web tools dead, same
  as today's client-build failure); `Searcher::new` failure after a
  successful load → search/research backends become error stubs
  carrying the reason, but `page_reader` is built independently via
  `PageReader::from_settings` (mirroring `aggregator.rs:581-588`
  config: body limit + renderer + cache TTL) so public `web_fetch`
  still works (test: malformed override file → loopback private fetch
  succeeds + `web_search` errs with settings reason; Searcher-build
  failure injected via test constructor → public fetch still works).
  Task 4 routes through `runtime.page_reader` (not
  `searcher.page_reader`); `None` only when settings load itself
  failed, in which case runtime construction already failed.
  Plain `for_tests` stays **Searcher-free**: fake backends +
  `PageReader::new(&Outgoing::default(), &[])` (there is no `Default`
  impl — `direct.rs:702-761`) so existing loopback fetch tests pay no
  settings load. Test seam: fork makes the existing test-client
  constructor public (`#[doc(hidden)] pub fn test_public_client`,
  currently `pub(crate)`) so adapter routing tests in mehh-tools can
  inject loopback DNS overrides; commit root `Cargo.lock`.
- [ ] **Step 4: Verify** mehh-tools web tests + mehh-search carried
  tests PASS; clippy clean.
- [ ] **Step 5: Commit** `feat(tools): policy hook, hardened embedded settings, search+research backends`.

### Task 3: `web_search` on Mehhsearch backend

**Files:** Modify `crates/mehh-tools/src/web/search_tool.rs`.

**Interfaces:** Via `WebRuntimeHandle::resolve()` → `search_backend`;
details `{"provider":"mehhsearch","resultCount":N,"cached":<memo hit>,
"unresponsiveCount":U}`. Rendering: `answers` (if any) prepended as an
`## Answer` block and `corrections` surfaced as a one-line note before
results — extend `format_search_results` so the existing 16,000-char
budget covers answers+corrections+hits+degraded-note together
(`unresponsiveCount` is the pre-cap count; note names capped);
when `unresponsive` is non-empty append the capped degraded note
(`Some sources unavailable: <names>`).

- [ ] **Step 1: Rework fixture** (`:213-240`): fake backend via
  `for_tests_with_backend`; drop Tavily loopback; assert rendering,
  details, progress; Err→Err; partial→Ok; fake outcome with
  `answers`+`corrections`+`unresponsive` → output contains the answer
  block, correction note, and degraded-source note.
- [ ] **Step 2: Implement together with the Step 1 tests** (merged
  red+green; pre-checks verbatim). **Step 3:** details per Step 1.
- [ ] **Step 4: Run** `cargo test -p mehh-tools --lib` PASS.
- [ ] **Step 5: Commit** `feat(tools): web_search backed by Mehhsearch`.

### Task 4: `web_fetch` public path — structured, format-aware

**Files:**
- Modify: `crates/mehh-search/src/fetch/mod.rs` (markdown helper),
  `crates/mehh-search/src/fetch/direct.rs` (`ServedBody::Markup` gains
  `media_type: Option<String>` — today it discards
  `PageBody::Text.media_type` at `served_resolved_with_origin:1204`;
  update all callers), `crates/mehh-search/src/fetch/render.rs`
  (destination-policy check before resource dispatch),
  `crates/mehh-search/tests/` (redirect/mime/renderer cases)
- Create: `crates/mehh-tools/src/web/mehhsearch_fetch.rs` (+ declaration)
- Modify: `web/fetch_tool.rs` (`FetchFormat` made **`pub` in place** —
  it lives there at `:34` and is the cache key type; do not move it),
  `web/fetch_tool.rs` (aliases, routing, cache source)

**Interfaces:**
- Engine: `pub fn markdown_from_html(html:&str, base:Option<&Url>, max:usize) -> String`.
- Adapter:
  ```rust
  pub struct PublicFetch { pub body: String, pub mime: Option<String>, pub final_url: String }
  pub async fn fetch_public(reader: &PageReader, url: &str, format: FetchFormat,
      cancel: &CancellationToken, deadline: Duration) -> Result<PublicFetch, String>
  ```
  Mime comes from the extended `ServedBody::Markup.media_type`
  (effective output mime: converted HTML → `text/markdown`, non-HTML
  preserved, PDF extraction → `text/plain`).
  markdown+HTML→convert w/ final_url base; markdown+other→body;
  text→extracted; html→raw (PDF→text, documented). Cancel+deadline select!.
  Renderer degradation is mandatory: embedded settings force
  `page_renderer_fallback=Static` (Task 2), so a missing/failing
  renderer command falls back to plain fetch instead of failing the
  request. The private local stage-1 path never invokes the renderer.
- Routing: `allow_private_urls`→local stage-1; else `fetch_public`
  via `runtime.page_reader` (Task 2 representation; renderer flows
  through it when operator configured a command — no adapter
  involvement).
- Cache source `"mehhsearch"` reusable like `"local"` — implement by
  setting `used_remote_extract=false` for engine results (the
  `source != "local"` classification at `fetch_tool.rs:458` must not
  make public entries unreusable once the fallback filter is deleted).
  Mime fallback when `PublicFetch.mime` is `None`: by format
  (markdown/text → `text/plain`, html → `text/html`), pinned by test.
  Sandbox check-count invariant: local path keeps exactly-one check
  (existing `SANDBOX_URL_CHECK_COUNT==1` test); public path deliberate
  count is 2 (adapter initial + funnel hop-0) — pin with a new test
  stating the difference instead of silently changing it.
- Params aliases `query`/`heading`, canonical precedence.

- [ ] **Step 1: Tests** — engine: public→private redirect (Err+0 hits);
  headings/links; JSON/text passthrough with mime preserved; PDF text
  (gated on `pdftotext`, Task 1); converted HTML document exceeding
  20,000 chars (`FETCH_INLINE_MAX_CHARS`, `output.rs:10`) with content
  beyond char 20,000 verified in the spill; renderer: missing
  executable / nonzero exit / timeout / cancellation all degrade to
  static fetch, arguments byte-identical to settings, rendered-fixture
  success, denied sub-resource host receives 0 requests.
  Adapter: both routings; spy-checker ordering; alias precedence;
  spill+contentType via output formatter.
- [ ] **Step 2: Implement together with the Step 1 tests** (merged
  red+green — no separate red run; Step 4 verify is the single compile).
- [ ] **Step 4: Run** mehh-tools web + engine tests PASS.
- [ ] **Step 5: Commit** `feat(tools): web_fetch public path via Mehhsearch (structured, format-aware)`.

### Task 5: `web_research` tool wiring

**Files:**
- Create: `crates/mehh-tools/src/web/research_tool.rs` (+ declaration in `web/mod.rs`)
- Modify (explicit wiring checklist — every site where `web_search`/
  `web_fetch` are special-cased):
  `crates/mehh-tools/src/lib.rs` selection (`:99-172`, `:261-278`) +
  read-only lists; `agent_session/mod.rs:2709-2731` parent/child
  reload + stale-tool removal; `tool_inspection.rs:2443-2456,2520-2524`
  network classification + sandbox gating;
  `audit.rs:1077-1104` untrusted-output wrapping incl. deferred calls;
  `permissions.rs:1251,1724` query rules + previews;
  `interactive/events/input.rs:58` Always-Allow auto-scope refusal;
  `system_prompt.rs:158` + `subagent/runner.rs:1539` prompt availability;
  `wiring_contracts.rs:96,158,249` contract args + read-only arrays;
  `main.rs:1635-1650,1687-1708` CLI counts/exclusions (within the
  first range: `:1638` default 12→13, `:1650` exclude-`bash,edit`
  10→11) **plus**
  `main.rs:1677` (`--exclude-tools subagent,todo` count 12→13; note
  web-disabled count at `:1696` stays **10** arithmetically — 13−3 —
  do not bump it; and `:1705` exclude-list test must add
  `web_research` to its exclude string at `:1701` to stay 10, with
  name predicates at `:1699/:1708` gaining research — decide in the
  test edit, both arithmetic branches stated here) plus mehh-tools
  `lib.rs` test counts (`:734` 12→13, `:758` 12→13, `:763` 13→14,
  `:782` 11→12, `:795` disabled-all stays 10 with predicate gaining
  research-absence, `:805` provider-disabled stays 11 with predicate
  gaining research-absence) and `main.rs:1836-1861` shared-instance pin
  (add `web_research` to the parent/child `Arc::ptr_eq` list and the
  `--tools subagent` fallback child-gain asserts — these fail
  silently if omitted, so list them explicitly);
  `mehh-ai/src/anthropic.rs`: **production change** — add
  `"WebResearch"` to `CLAUDE_CODE_TOOLS` (`:235-236`) plus canonical
  pin tests (`web_research`→`WebResearch` in the roundtrip test at
  `:3236-3257` alongside web_search/web_fetch pins, reserve-exact-match
  and declared-collision cases mirroring `:4036-4051,4305-4316`); do not
  "fix" tests to expect the snake name;
  `subagent/tests.rs:491-497` research-mode whitelist + `:665-701`
  guidance tests (add `web_research`);
  `mehh-cli/src/bootstrap.rs` reload tests extended with
  `web_research` gain/lose/exclusion cases (parent + child) covering
  **all four directions** — gain parent+child, lose parent+child on
  reload-disable (no existing lose test exists for web tools; mirror
  the gain tests at `:911-980` and `:982-1101` including a faux-script
  child research call mirroring `:916`), reload-exclusion persistence,
  and the exclude-list roles at `:1004`/`:1071` analogues. In
  `agent_session/mod.rs` **both** sites change: the `web_names` array
  (`:2712`) and the retain match (`:2731`);
  `agent_session/tests.rs` cases updated alongside;
  `.agents/wiring_manifest.json:100` builtin manifest (enforced by
  `anti_drift_guardrails.rs:1941`) — explicitly **add
  `research_tool.rs` to `tracked_registries.builtin_tools`** in this
  task (it impls `AgentTool`, so exact-set equality fails without it);
  manifest + bin-test updates happen **in this task**, not Task 6. Confirm by `rg -w 'web_fetch' crates/*/src`
  that no site is missed; fetch-specific spill-search and
  Anthropic canonical-name tests need no duplication.

**Interfaces:**
- Tool: name `web_research`, label `Web Research`, read-only, Parallel,
  with an **explicit `fn is_read_only()` override** returning
  `Some(true)` mirroring `search_tool.rs:118` (anti-drift requires the
  literal override in every `AgentTool` impl,
  `anti_drift_guardrails.rs:2526-2527` — the trait default `None`
  loses research-mode subagent admission and chat mode);
  **`is_speculatable()` stays the default `false`** (never override —
  research egresses; speculative execution would bypass inspection).
  Description (exact intent): multi-source research synthesis with
  citations; expensive — prefer `web_search` for quick lookups, use
  `web_research` when several sources must be compared/verified.
  Params: `query` (required string), `max_sources` (default 8),
  `max_queries` (default 5) — bounds stated **in descriptions only**
  (no `minimum`/`maximum` schema keys: the agent validation layer
  rejects out-of-range args before `execute`, cf. `web_search`
  precedent); tool-level parsing mirrors fetch strictness
  (null→default, non-integer→Err). **No** renderer/command/settings-
  override params exist. Aliases steer one-way: `web_search`
  description gains one clause pointing deep synthesis to
  `web_research`.
- Prompt truth tables (3 booleans, **separate surfaces**):
  `system_prompt.rs` owns the preamble + "live internet" rule —
  active whenever **any** of the three tools is present
  (research-only included; today `(false,false)` gets the basic
  preamble and no live-internet rule), without overriding an explicit
  custom prompt (existing precedence at `system_prompt.rs:162`);
  keep `DEFAULT_PREAMBLE_WEB` text **byte-identical**, extending only
  the selection guard — if any new preamble text is introduced,
  `is_default_preamble` (`system_prompt.rs:137-143`) must recognize it
  too, or reload/MCP-sync freezes it as a custom prompt;
  `subagent/runner.rs:1538-1553` owns only a guidance sentence —
  extend its 2-boolean match to 3 booleans with research steering
  text, no preamble concepts there. Each tool named only when present
  in rule text; research-only + mixed-arm tests assert absent tool
  names never appear.
- Execute: sandbox pre-check like `web_search`
  (`check_sandbox_network_for_url(..., None)`) — construction in
  `lib.rs` **must** call `.with_sandbox_config()` +
  `.with_sandbox_explicit_network_off()` on this tool (fetch does not
  get the setters; copying its pattern would silently lose the
  explicit-network-off pre-check); disabled/provider checks identical
  to search; delegates to
  `runtime.research_backend.research(..., timeout =
  config.effective_timeout_seconds(), &progress)` (progress from
  `on_update`, same adapter pattern as `search_tool.rs:151-152`)
  returning `ResearchOutcome`; the tool then formats
  `outcome.markdown` **once** via
  `format_fetch_content_with_options_async` (intent/section/lines
  none, `allow_intent_extract=false`, md) and builds details from
  the returned `FormattedOutput` exactly:
  `{"provider":"mehhsearch","sourceCount":N,"truncated":bool,
  "spilledPath":<path|null>,"contextSavings":{"rawBytes":R,"sentBytes":S}}`
  (never re-format in the backend, never double-count bytes;
  warnings already inside the markdown, so the spill contains them).
- Enablement: included iff `web_search` would be (same resolver path);
  `--exclude-tools web_research` supported by the generic mechanism.
  Registration details: append `web_research` **last** in
  `ALL_TOOL_NAMES` (cached tool-defs prefix stability in agent loop);
  add `WebResearchTool` to `web/mod.rs` pub uses and `lib.rs`
  re-exports (parity with search/fetch); when no event sink exists,
  pass a no-op `ProgressFn` (same adaptation as search);
  `web_research` is **last** also in selection order by construction
  of the stable sort.

- [ ] **Step 1: Failing tests:** fake research backend via
  `for_tests_with_research` → output contains source URL/quote from
  fake report (details keys asserted exactly:
  provider/sourceCount/truncated/spilledPath/contextSavings{rawBytes,
  sentBytes} present with formatter-derived values); disabled → Err;
  clamp assertions pinned exactly:
  missing→default (8 sources / 5 queries), `0`→minimum (1),
  `999`→maximum (20 / 8) — direct-execute level, schema has no
  numeric bounds;
  `null`→default, `2.5`/`"3"`→Err; schema contains no
  renderer/command keys and no `minimum`/`maximum` keys;
  `!tool.is_speculatable()`; explicit-network-off pre-check test
  (mirror `lib.rs:1218-1228`); NeverAllow query case-insensitive +
  AlwaysAllow query match + extra-args spoof mirrors
  (`permissions.rs:2802-2839,3868-3891`, integration
  `test_tool_inspection.rs:336-375`); chat-mode allows research;
  interactive Always-Allow refusal (`interactive/tests.rs:10059-10086`
  pattern);
  selection/reload/exclusion: default list includes `web_research`,
  `--exclude-tools web_research` removes it, research-only selection
  (`--tools web_research`) works, parent reload removes it when web
  disabled and child (subagent) prompt lists it when enabled;
  mode-filtered membership: `filter_tools_for_mode` for
  research/review/planner/evaluator/coding all contain
  `web_research` under a properly annotated tool (catches the
  annotation-fragile admission path, not just the prompt listing);
  checker pins through the real `UrlPolicyChecker`: Approve-mode
  search redirect fails that engine only (partial results survive),
  research `AskBefore` source fetched without per-source prompt while
  `NeverAllow` source is excluded, Allowlist-mode session
  (`allowedDomains=["crates.io"]`) blocks engine destinations with
  zero requests; Auto-classifier pin (classifier invoked for
  `web_research`, mirroring web_search at `tool_inspection.rs:2443`);
  mixed prompt arms (search+research, fetch+research, all-three)
  name only present tools, and an explicit custom prompt is not
  overridden by the web preamble.
- [ ] **Step 2: Implement together with the Step 1 tests** (merged
  red+green — no separate red run; Step 4 verify is the single compile).
- [ ] **Step 3: Implement** tool + full wiring checklist + prompt mention.
- [ ] **Step 4: Run** `cargo test -p mehh-tools --lib`,
  `cargo test -p mehh-coding-agent --lib` (prompt/session tests),
  `cargo test -p mehh-ai --lib` (canonical-name pins actually execute),
  `cargo test -p mehh-cli --test wiring_contracts --test anti_drift_guardrails --test workspace_guardrails`,
  `cargo test -p mehh-cli --bin mehh --target-dir "$env:TEMP\mehhsearch-cli-test"` PASS.
- [ ] **Step 5: Commit** `feat(tools): web_research tool backed by Mehhsearch research pipeline`.

### Task 6: Collapse provider surface; delete legacy backend + stage-2

**Files:**
- Modify: `web/types.rs` (drop `ProviderId`; **retain** `ProviderError`,
  `SearchHit`), `web/mod.rs` (drop `WebConfig.endpoints` +
  `fetch_fallback`; **retain** `execute_redirect_loop`), `web/fetch_tool.rs`
  (delete `run_stage2_extract` + fallback helpers), `src/lib.rs`,
  `mehh-coding-agent/src/settings.rs` (**delete** `fetch_fallback`
  field from `WebSettings` + merge/to_web_config/escalation lines),
  `mehh-cli/tests/anti_drift_guardrails.rs`
  (registry replacement + settings-field-consumption stays green by
  field deletion), `.agents/wiring_manifest.json`,
  `mehh-cli/tests/wiring_contracts.rs`, `mehh-cli/src/main.rs` tests
- Retain explicitly (deletion-day checklist): `web/html_markdown.rs`
  (local stage-1 only), `web/mod.rs::execute_redirect_loop`,
  `types.rs::ProviderError` (helpers being relocated return it),
  and relocate `native::rank::{tokenize_query_terms,
  extract_relevant_passages_scored}` (+ `ExtractedPassage` deps) into
  `output.rs` or new `web/passages.rs` **before** deleting `native/`
  (`output.rs:364-372` depends on them for intent extraction)
- Delete: `web/providers.rs`, `web/router.rs`, `web/native/**`,
  `web/mcp_rpc.rs` (relocate needed bounded-read/cancellable-send helpers first)

**Interfaces:**
```rust
pub enum WebProviderChoice { Mehhsearch, Disabled } // Default: Mehhsearch
#[serde(rename_all = "lowercase")]
pub enum WebProviderSetting {
    #[serde(alias = "auto", alias = "mehh", alias = "exa", alias = "parallel",
             alias = "firecrawl", alias = "tavily", alias = "tinyfish", alias = "keenable")]
    Mehhsearch,
    Disabled,
}
```
Stage-2 retirement: local stage-1 outcome final (403 per existing
terminal mapping; SPA shell as-is — the retained private/local path
never invokes the engine renderer, configured or not).

- [ ] **Step 1: Word-boundary inventory** incl.
  `ProviderId|WebEndpoints|NativeEndpoints|WebRouter|fetch_fallback|run_stage2|SearchHit|ProgressFn`
  (`CustomProviderId` untouched).
- [ ] **Step 2: Failing tests:** settings spelling table — every legacy
  spelling (`auto, mehh, exa, parallel, firecrawl, tavily, tinyfish,
  keenable, mehhsearch`) → `Mehhsearch` → serializes `"mehhsearch"`
  (enum keeps `rename_all="lowercase"`); `disabled`; unknown
  (`unknown_vendor`, `searxng`) → load Err (`searxng` is **not** an
  alias despite the env-var alias of the same name); escalation
  matrix: global `disabled` × project {mehhsearch, auto, exa} →
  dropped; global {mehhsearch, exa} × project `disabled` → kept;
  global `exa` × project `keenable` → kept (same variant, replaces
  old switch-pin test); global absent × project `mehhsearch` → kept;
  global absent × project `disabled` → kept (tighten from default);
  (wiring_contracts fixtures at `:279-324` gain explicit global/project
  `provider` keys for the redesigned clamp assert — they currently
  carry no `provider` key at all);
  `fetchFallback`/`fetch_fallback` keys load-and-ignore, canonical
  save drops them (wiring_contracts `:353` fetch_fallback escalation
  assert redesigned to a provider-rank clamp assert — not naming-only;
  pinned fixture example: global `{"provider":"disabled"}` × project
  `{"provider":"mehhsearch"}` → effective `Some(Disabled)`);
  stage-2 replacements (403 terminal, SPA-as-is, cancellation, policy).
- [ ] **Step 3: Implement together with the Step 2 tests** (merged
  red+green — no separate red run; Step 5 verify is the single compile).
- [ ] **Step 4: Implement** collapse/deletions/relocations; remove the
  now-dead `(rank==1 && proj != base)` switch-pin clause
  (`settings.rs:849` — single rank-1 variant makes it unreachable);
  `web_provider_rank`: `Mehhsearch=>1`, and the `:846`
  `unwrap_or(WebProviderSetting::Auto)` default becomes
  `unwrap_or(WebProviderSetting::Mehhsearch)`;
  anti-drift registry replacement (named, not generic): replace
  `web_provider_id_registry_stays_exhaustive_across_web_engine`
  (`anti_drift_guardrails.rs:2959-3040`) with equivalent-strength
  checks — `WebProviderChoice` has exactly `{Mehhsearch, Disabled}`,
  all 8 legacy alias spellings present in `settings.rs`, and
  `backend.rs`/`mehhsearch_fetch.rs`/`research_tool.rs` exist with
  `search_tool.rs` referencing `SearchBackend`; manifest: `web_providers` family pruned to
  `types, search_tool, fetch_tool, backend, mehhsearch_fetch,
  research_tool` (family stays non-empty; `backend`/`mehhsearch_fetch`
  do **not** join `builtin_tools` — they don't impl `AgentTool`);
  contracts naming-only updates except the fetchFallback redesign above.
- [ ] **Step 5: Verify:** grep clean; `cargo test -p mehh-tools --lib`,
  `-p mehh-coding-agent --lib`,
  `-p mehh-cli --test wiring_contracts --test anti_drift_guardrails --test workspace_guardrails`,
  `cargo test -p mehh-cli --bin mehh --target-dir "$env:TEMP\mehhsearch-cli-test"` PASS.
- [ ] **Step 6: Commit** `refactor(tools): remove legacy web providers and remote extract; Mehhsearch is the backend`.

### Task 7: Verification, footprint smoke, docs

**Files:** Modify `README.md`, `SCOPE.md`, `.github/workflows/ci.yml`
+ `macos.yml` (poppler/timeout edits landed in Task 1 — Task 7 only
verifies), and the landing page
(`landing/src/data/projects.ts`, `landing/src/components/editorial-features.tsx`,
`landing/src/App.tsx` — they currently advertise the deleted
7-provider/WebRouter/Stage-2 design and omit the new crate; CI ignores
`landing/**` so nothing catches staleness except this step).

- [ ] **Step 1: Full checks:** check/clippy/test both crates +
  cargo-deny; CI-equivalent `cargo check --all-targets` with
  `-D warnings` on affected crates; record build durations vs
  30-min/10-min CI budgets. Poppler: add the `pdftotext` install step
  to the workflow(s) that run mehh-search tests (locate via
  `rg 'cargo test' .github/workflows/`; upstream installs Poppler in
  its CI, `vendor` `.github/workflows/ci.yml:37-48` pattern: apt on
  Ubuntu, `brew install poppler` on macOS, choco + PATH fix on
  Windows) — if no current job runs these tests, add the step to the
  existing test job and note it in the commit. Poppler steps must
  respect the workflow guardrail (no cargo inside multiline
  `run: |` blocks); Windows needs the `pdftotext.exe` PATH fix from
  the upstream pattern. Contingency:
  if cold-cache durations approach the 30-min/10-min budgets, raise
  `timeout-minutes` in `ci.yml`/`macos.yml` in this task and record why.
- [ ] **Step 2: Smoke:** `web_search`, `web_fetch` (markdown/html/aliases),
  `web_research` quick query, sandbox-off blocks all three,
  `--exclude-tools` each; zero `rustxng` in outputs (attribution excluded);
  landing cleanliness:
  `rg -i 'WebRouter|MehhNative|keyless|Stage-2|Stage 2|Auto-Enrich|Exa|Tavily|Firecrawl|TinyFish|Keenable|RRF|DuckDuckGo' landing/src/data/projects.ts landing/src/components/editorial-features.tsx landing/src/App.tsx`
  returns no stale claims (case-insensitive — capital-K "Keyless"
  survived a case-sensitive grep in audit); docs verification:
  `rg -w 'web_search|web_fetch' AGENTS.md TEAM.md TEAM-GUIDE.md TEAM-SETUP-PROMPT.md`
  expected zero hits (evidence the no-edit decision, not an assumption);
  record final recursive source line count.
- [ ] **Step 3: Footprint:** RSS idle/after-search/peak vs upstream
  standalone estimates (labeled estimates until measured).
- [ ] **Step 4: Docs:** backend, canonical providers, `web_research`,
  policy hook, public-only search, retired `fetchFallback`, renderer
  operator-only rule + `Static` fallback, direct-only transport (no
  proxy routing in embedded mode), fetch-redirect limitation (incl.
  research source-page fetches after their pre-fetch check), SPA
  shell behavior without renderer, Poppler (`pdftotext`) runtime
  prerequisite for PDF extraction, license split (MIT crates vs
  AGPL `mehh-search` — README license line + crate table gains the
  `mehh-search` row, edition note updated), Allowlist-mode operator
  burden (search works degraded with any kept engine allowlisted;
  all ~35 engine domains needed for full coverage; research source
  pages are equally allowlist-bound),
  checker-semantics decisions (Approve-mode redirect fail-closed
  accepted; research AskBefore = consent by initial approval, Deny
  always blocks), and the settings-canonicalization side effect
  (any settings save rewrites provider spellings to `mehhsearch`).
- [ ] **Step 5: Commit** `docs: Mehhsearch is the built-in web backend`.
