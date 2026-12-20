# Mehhsearch rebrand + in-process integration design

Date: 2026-12-18
Status: approved by owner (flip-auto option), revised same day:
vendor copy deleted after migration; build-cost wording corrected.

## Intent and why

Replace Mehhcode's built-in web search/fetch backend (7 keyless remote
providers in `crates/mehh-tools/src/web/providers.rs` + failover `router.rs` +
hand-written `native/` sources) with the owner's own metasearch engine
(source at `C:\Users\Admin\AppData\Local\Temp\Mehhsearch source`, v0.70.1,
currently vendored at `vendor/rustxng/`). The engine does parallel
multi-engine aggregation natively instead of depending on remote provider
APIs, and rebranding it as **Mehhsearch** makes it a first-class part of
Mehhcode rather than an external reference.

The engine already implements web fetch end-to-end
(`src/fetch/direct.rs` `PageReader::read/raw/served_resolved`, page cache,
robots, PDF, optional rendering, plus MCP `read_page`/`scrape_page`).
Integration is an adapter over existing fetch/search code, not new
fetch implementation.

## Goals

- Responses keep the exact existing tool contracts:
  `web_search {query, max_results}` and
  `web_fetch {url, format, timeout?, intent?, section?, lines?}` — plus
  `query` as an alias of `intent` and `heading` as an alias of `section`
  (canonical name wins when both are present), including markdown output,
  spill-to-disk, heading/line slicing and the 1h cache semantics in
  `fetch_tool.rs` / `output.rs`.
- A new `web_research {query, max_sources?, max_queries?}` tool runs
  the kept research pipeline under whole-run budgets and returns a
  markdown evidence report; it is read-only and follows `web_search`
  enablement.
- Sandbox policy stays the outermost layer: live `UrlPolicyChecker`
  (sandbox network mode + approval rules) is consulted before any fetch,
  exactly as today via `check_local_hop_policy`.
- `web.provider = "auto"` (the default) resolves to Mehhsearch immediately;
  the 7 legacy providers are removed in the same effort, not kept in parallel.
- Startup stays lazy: the engine (`Searcher`) is built on first web-tool
  call via the existing `LazyWebRuntime`/`OnceLock` pattern, so sessions
  that never use web tools pay ~0.
- Idle RAM cost is expected near the engine's standalone measurements
  (~24 MiB idle, ~81 MiB peak per search in
  `vendor/rustxng/docs/LIGHTWEIGHT.md` — estimates until measured in the
  integrated CLI), paid only after first use.
- The old `vendor/rustxng/` copy is deleted once the rebranded in-tree
  copy builds green; no duplicate engine tree remains in the repo.

## Non-goals

- No Mehhsearch HTTP server / MCP stdio surface inside Mehhcode; only the
  library API (`Searcher`, fetch/content extraction) is consumed.
- Only the modules inventoried under "Trimmed scope" below are carried
  into `crates/mehh-search`. Everything else from the upstream tree —
  web server/UI, MCP server, crawler, real local index, standalone
  binaries, SDKs, bench/fuzz/docs — stays out.
  Mehhcode is a coding agent that needs search + fetch, not a search
  engine product.
- No tantivy local index by default (`local_index_path` stays empty);
  clean-profile local indexes are out of scope for this integration.
- No other new agent-visible tools (`scrape_page`, ...) in this pass.
  The one exception is `web_research` (below), carrying the engine's
  research pipeline as a first-class tool because the owner explicitly
  kept that feature.

## Constraints

- **License (owner decision):** Mehhcode crates are MIT; Mehhsearch is
  AGPL-3.0-or-later (SearXNG-derived). Owner accepts that a distributed
  binary containing Mehhsearch carries AGPL obligations for that part.
  The integrated `mehh-search` crate keeps its AGPL LICENSE/NOTICE.
  The temporary `vendor/rustxng/` copy is a migration source only and is
  removed after the copy is verified (Task 1 of the plan).
- **Edition/toolchain:** integrated crate is edition 2024 (rust-version
  1.89) inside a 2021 workspace. Per-crate edition is allowed by Cargo;
  the crate keeps its own dependency pins and feature set.
- **Build size and time:** build the integrated crate with
  `--no-default-features` (drop `db-engines`: postgres/mysql/mongo/sqlite
  clients) — measured standalone binary drops 35.8 MB → 27.3 MB with no
  measured RAM/perf difference. Compile cost is paid **once** (first or
  cold build, including CI): after that Cargo caches the engine's
  artifacts, so later changes confined to Mehhcode code do not recompile
  Mehhsearch — only the final binary relinks. Recompiling the engine
  happens only when its own sources/dependencies change.
- **Settings compatibility:** existing `settings.json` values
  (`"mehh"`, `"exa"`, `"parallel"`, `"firecrawl"`, `"tavily"`,
  `"tinyfish"`, `"keenable"`) must not break config loading. They are
  serde aliases of the single `Mehhsearch` variant and serialize back
  canonically as `"mehhsearch"`; `"disabled"` still disables search.
  `fetchFallback` field is deleted (serde ignores the unknown key on
  load; canonical saves drop it — there is no remote-extract fallback
  anymore).
- **Redirect policy gap (public `web_fetch` + research source pages):** Mehhsearch's page
  fetcher validates public-address DNS and its own redirects
  internally; Mehhcode cannot interpose the approval checker on hops
  inside it. The initial URL is policy-checked by Mehhcode before
  delegation, and private/loopback targets (`allow_private_urls`)
  keep using the existing local fetch path, which checks every hop.
  This path-scoped gap does **not** apply to search/research engine
  requests, which go through the hooked network funnel with per-hop
  checks (see checker semantics under `web_research`); research
  source-page fetches are policy-checked *before* fetch, then follow
  fetcher-internal redirects under the same documented gap as
  `web_fetch`. This gap is documented, not hidden.

## Approaches considered

- **A. Native clean-room subset** in `mehh-tools` (the uncommitted
  `native/` extensions): keeps MIT purity and contracts, but only a
  handful of sources and permanent scraper maintenance. Rejected: owner
  wants their full engine integrated.
- **B. External process** (spawn Mehhsearch via MCP stdio or localhost
  HTTP): full engine, clean license separation, but binary discovery/
  lifecycle on Windows, plus `read_page` only accepts URLs returned by
  `search` in-session, which breaks arbitrary-URL `web_fetch`. Rejected
  by owner in favour of direct integration.
- **C. Hybrid** (native default + optional endpoint): safest migration,
  but two systems to maintain indefinitely. Rejected: owner chose the
  one-shot flip.
- **D. In-process library integration (chosen):** full engine, no process
  management, same egress IP either way. Costs: AGPL reach (accepted
  above), +~28–36 MB binary on disk (pages are mapped, only touched
  pages resident), one cold compile of the engine. RAM at runtime is
  expected near the standalone ~24 MiB idle / ~81 MiB peak estimates,
  and only after first use (verified by measurement in Task 7).

## Design

### Rebrand: rustxng → mehhsearch

In the integrated crate (`crates/mehh-search/`):

- `Cargo.toml`: package name `mehh-search`, lib name `mehhsearch`
  (no binary targets are carried); repository/instance strings updated;
  `version_string` output rebranded; upstream `readme` key dropped
  (README not carried into the integrated crate).
- All `rustxng::` paths → `mehhsearch::` across `src/`.
- Settings defaults embedded via `include_str!` (`settings*.toml` at
  crate root): instance name `Mehhsearch`; `SEARXNG_SETTINGS_PATH` env
  override gains a `MEHHSEARCH_SETTINGS_PATH` alias (old name kept).
- Only the inventoried modules are copied (see Trimmed scope), plus
  the data files kept code embeds (`settings*.toml`,
  `src/data/external_bangs.tsv` via `include_str!`), so relative
  include paths keep working. `bench/`, `fuzz/`, `sdk/`, `docs/`,
  `tools/` of upstream are not carried over except what the crate's
  own tests need.
- After the copy passes `cargo check` + its carried tests, the old
  `vendor/` tree (including `vendor/rustxng` and `vendor/README.md`)
  is deleted and the `exclude = ["vendor/rustxng"]` line is removed
  from the root `Cargo.toml` in the same commit.

### Trimmed scope (what is actually carried over)

Kept — the search-quality core and the fetch path:

- Search: `aggregator`, `engine/` (registry/state/util/xml/xpath),
  `engines/` **pruned to the engines enabled in the standard profile**
  (~35 of 228 files; `settings.toml` marks 238 of 273 entries
  `disabled = true`), `network`, `settings`, `query`, `results/`
  (merge/rank/quality), `cache`, `metrics`, `quality`, `categories`,
  `locales`, `robots`, `external_bangs`, `official` (article-quality
  logic; its probe fetch is disabled), `plugins/` **minus**
  `tor_check`/`ahmia_filter`/`infinite_scroll` (unrelated egress and
  web-UI features; PluginManager + `unit_converter` stay),
  `answerers/` (kept per owner decision; weather egress goes through
  the Network funnel, so the destination policy covers it),
  `version`, `budget`.
- Fetch: `fetch/` (`direct`, `cache`, `pdf`, `language`, `render`;
  DeepSeek external backend dropped, `Direct` forced — the page
  renderer is kept but only runs when the operator configures
  `page_renderer_command` in their Mehhsearch settings file; tool
  parameters can never set it; renderer fallback is forced to `Static`
  in the embedded profile so a broken/missing renderer degrades to
  plain fetch instead of failing), `src/content.rs` + `content/`
  (markdown/text extraction).
- Research (owner-kept): `research/` (planner/executor/budget/stream)
  and `evidence/` (quotes, independence, compare, timestamps),
  exposed as the agent tool `web_research` (below). `deep_research.rs`
  is carried only if kept code references it.

Dropped: `web/` (HTTP server, UI, scrape/crawl/research APIs),
`mcp/`, `crawler/`, `crawl.rs`, `plugins/tor_check.rs`,
`plugins/ahmia_filter.rs`, `plugins/infinite_scroll.rs`,
`localindex/` real BM25/tantivy index (replaced by a no-op stub module
so `aggregator`'s index handles always resolve to "no index"),
`client.rs`, `extract.rs`, `probe.rs`, `diagnostics.rs`, `update.rs`,
`autocomplete.rs`, `main.rs` server binary, `src/bin/*` index tools,
`static/`, `templates/`, and upstream `bench/`, `docs/`, `sdk/`,
`fuzz/`, `tools/`, `examples/`. Dropping these also drops their
dependencies (`axum` as a production dep → dev-only for carried tests,
`askama`, `rmcp`, `tantivy`, `tower-http`, `self-replace`, `semver`
where unreferenced; `tiktoken` stays because the research budget uses
it). The pruned `settings*.toml` files keep only the kept engines. Any
remaining cross-references from kept modules into dropped ones are
resolved with minimal feature-off stubs (behavior: empty/no-op),
never by carrying the dropped feature.

### `web_research` tool

New read-only, parallel agent tool backed by the engine research
pipeline: `{query, max_sources?, max_queries?}` → a markdown evidence
report (findings backed by quoted sources). It shares `web_search`'s
enablement (available when web tools are enabled and the provider is
not disabled) and sandbox posture: engine destinations pass the
destination-policy hook, and the fork's research executor consults the
same policy before fetching each source page (denied sources are
skipped, never fetched). Whole-run budgets (time, queries, sources,
tokens) come from the engine's research settings.
Checker semantics are a documented decision, not an accident: in
Approve mode a denied/asked redirect hop fails that *engine* (per-
engine isolation; partial results still return) or excludes that
research *source* — the whole call fails only when nothing succeeds
(fail-closed, accepted); for research source pages, `NeverAllow`
excludes the source while `AskBefore` does not prompt per-source
(consent is the initial tool-call approval). Query-based rules apply
to the tool call itself; destination checks (funnel pre-fetch +
hops, research pre-fetch) run under the existing
`web_fetch`-identified checker context, scoped as described in the
redirect-gap constraint.

### Crate placement

- New workspace member `crates/mehh-search`: package name
  `mehh-search`, lib name `mehhsearch`, no binary targets.
- Workspace guardrails are part of the migration, not an afterthought:
  register the crate layer in `allowed_crate_layers()`, scope
  path-limited exemptions in `workspace_guardrails.rs` for the
  lints-inheritance and centralized-HTTP-constructor checks (engine
  code is upstream-shaped; all other crates keep the safeguards),
  allow `AGPL-3.0-or-later` in `deny.toml`, and commit the updated
  root `Cargo.lock`. The member's own `default` feature set is empty
  and the upstream `db-engines` feature is removed together with the
  database-backed engine implementations, so every build invocation
  configures the engine the same way.
- `crates/mehh-tools` depends on it by path.

### Adapter in `crates/mehh-tools/src/web/`

- `WebProviderChoice` collapses to `{Mehhsearch, Disabled}`; every
  legacy settings spelling deserializes (via serde aliases) to
  `Mehhsearch`. `ProviderId` is removed.
- `WebRuntime` gains a lazily-built `Arc<mehhsearch::aggregator::Searcher>`
  (Settings profile `standard`, `--no-default-features` build),
  constructed inside the existing `LazyWebRuntime::get()` path.
- `web_search`: build `SearchRequest` from `{query, max_results}`
  (clamp 1..=25 as today), call `Searcher::search`, render through the
  existing markdown formatter in `output.rs` so model-visible output
  and spill behaviour are unchanged. Multi-page recall comes from the
  engine's own `search.deep_pages` setting (paging-capable engines),
  bounded by one overall deadline, deduplicated by URL and truncated
  to `max_results`. Failure mapping follows the engine's per-engine
  outcomes: genuine empty success stays a success, total failure is an
  error, partial failure returns accumulated hits.
  **Search destination policy (non-regressible):** today the router and
  native sources policy-check every actual engine endpoint, and the
  production search client is public-only even when private fetch is
  allowed. The integrated engine gains a destination-policy hook in its
  network layer — wired to the live `UrlPolicyChecker` plus a
  public-only host check (initial URL via `check_url`, redirect hops
  via `check_redirect_url`, rechecked on cache hits), fail-closed,
  covering every outgoing engine request including redirects. The
  embedded runtime settings disable auxiliary request paths that cannot
  be hooked (official-sites probe, embedding client, engines with
  private HTTP clients, local indexes) and turn off engine-host DNS
  trust; loopback allowances exist only in test transports. Tests prove
  a disallowed endpoint receives zero requests.
- `web_fetch`: policy-check the initial URL with the live checker →
  when `allow_private_urls` is false, delegate to Mehhsearch's existing
  `PageReader` (reused from the `Searcher`, configured with a 5 MiB body
  limit to match today's `MAX_FETCH_BYTES`) with format-aware extraction:
  markdown via an engine-side `main_markdown` wrapper over the served
  markup (headings/links preserved, final URL as base), text via the
  reader's extracted text, `html` via `PageReader::raw`. All public-path
  calls run under the caller's cancellation token and timeout. Then run
  the existing `output.rs` formatting (intent passages, section slice,
  line slice, spill, cache; Mehhsearch-sourced cache entries are
  reusable like local ones). When `allow_private_urls` is true, the
  retained local stage-1 fetch (per-hop policy-checked) handles the
  request as today.
- Removed: `providers.rs` (7 remote providers), `mcp_rpc.rs` (remote
  extract transport — its cancellable-send helper is inlined/retained
  only where the local path still needs it), `router.rs` failover and
  `native/` (superseded by the engine). Stage-2 remote extract in
  `fetch_tool.rs` is deleted with them: the local path's stage-1
  outcome (including its HTTP-error mapping) is final, and
  `fetch_fallback` config is retired. Retained in `types.rs`:
  `SearchHit` (adapter-internal hit type, also used by interactive-TUI
  tests), `ProgressFn` (moved from `router.rs` to the backend module),
  and the error types still referenced by the adapter and local fetch.
  `FetchFormat` moves from private `fetch_tool` to shared `types`.
- `WebConfig` drops `endpoints: WebEndpoints`; gains nothing user-facing
  except the provider mapping above. `timeout_seconds` still clamps
  1..=120 and bounds engine/fetch calls via existing cancellation tokens.

### Settings surface (`crates/mehh-coding-agent/src/settings.rs`)

- `WebProviderSetting` collapses to `Mehhsearch` / `Disabled`: the
  `Mehhsearch` variant carries serde aliases for every legacy spelling
  (`auto`, `mehh`, `exa`, `parallel`, `firecrawl`, `tavily`, `tinyfish`,
  `keenable`) and serializes canonically as `"mehhsearch"`. The
  provider-escalation guard treats legacy spellings as pinned
  Mehhsearch. Round-trip tests cover every legacy spelling, canonical
  output, disabled, unknown values and global/project merging.

## Verification

- Existing contract suites must stay green without weakening assertions:
  `mehh-tools` web tests (search/fetch tool contracts, sandbox policy),
  `mehh-coding-agent` tool_inspection sandbox-gating tests,
  `mehh-cli` `wiring_contracts` + workspace guardrails.
- New tests: adapter maps `max_results` paging; legacy settings values
  load and resolve to Mehhsearch; private-URL fetch still takes the
  local hop-checked path; engine endpoints can be pointed at loopback
  fakes (Settings-driven, like today's `NativeEndpoints` tests);
  checker pins through the real `UrlPolicyChecker` (Approve-mode
  search redirect fails that engine only; research `AskBefore` source
  fetched without per-source prompt while `NeverAllow` excludes;
  Allowlist-mode session blocks non-allowlisted engine hosts with
  zero requests); Auto-classifier invoked for `web_research`;
  mode-filtered subagent membership for `web_research`.
- Manual smoke: `cargo check -p mehh-tools`, then a real
  `web_search`/`web_fetch` call in chat mode; record idle/peak RSS of
  `mehh.exe` with and without a web call to confirm lazy cost.
- `cargo check/clippy -p mehh-tools` and `-p mehh-search` clean under
  their respective lint sets.

## What is left to the builder

- Order of file deletions vs adapter landing (keep tree compiling at
  each step; grep all `ProviderId`/`WebEndpoints` callers first and
  update siblings in lockstep).
- Exact internal funnel point for the destination-policy hook inside
  the engine network layer (the zero-request tests are the arbiter).
