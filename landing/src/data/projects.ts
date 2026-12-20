export interface TuiToolCall {
  toolName: string
  argsSummary: string
  meta?: string
  detail?: string
  diffLines?: ReadonlyArray<{
    kind: "ctx" | "del" | "add"
    text: string
  }>
}

export interface TuiScenario {
  id: string
  tabLabel: string
  modelLabel: string
  providerSlug: string
  modeTag: string
  sessionId: string
  cwd: string
  userPrompt: string
  thoughtSummary: string
  thoughtExpandedLines: ReadonlyArray<string>
  toolCalls?: ReadonlyArray<TuiToolCall>
  assistantLines: ReadonlyArray<string>
  copyCommand: string
  thinkingStatus: string
  ctxPct: number
  usageSummary: string
  costSummary: string
}

export interface SearchPipelineMode {
  id: string
  label: string
  queryExample: string
  stage1Sources: string
  stage1Budget: string
  stage2Enrich: string
  routerChain: string
}

export interface ContextEngineTab {
  id: string
  label: string
  sourceFile: string
  summary: string
  codeLines: ReadonlyArray<string>
  copyText: string
  copyLabel: string
  footnote: string
}

export interface ArchitectureLayer {
  layer: string
  name: string
  crates: ReadonlyArray<{
    name: string
    role: string
  }>
}

export interface CompanionProject {
  id: "kbrowser" | "optimum-geogebra" | "karmalaucher"
  index: string
  name: string
  tagline: string
  summary: string
  repoUrl: string
  stack: ReadonlyArray<string>
  highlights: ReadonlyArray<string>
  accentLabel: string
}

export const MEHH_REPO_URL = "https://github.com/karmavn/Mehhcode"

export const MEHH_INSTALL_COMMAND =
  "git clone https://github.com/karmavn/Mehhcode.git && cd Mehhcode && cargo install --path crates/mehh-cli"

export const MARQUEE_CAPABILITIES: ReadonlyArray<string> = [
  "Embedded Mehhsearch",
  "Deterministic Research",
  "Fail-Closed Policy Hook",
  "Direct-Only Transport",
  "BM25 Deferred MCP",
  "Brace-Aware Analyzer",
  "Lead / Worker Routing",
  "5-Layer Rust DAG",
  "JSONL v3 /tree & /fork",
  "30 Slash Commands",
]

export const TERMINAL_MODES: ReadonlyArray<TuiScenario> = [
  {
    id: "live",
    tabLabel: "Live TUI",
    modelLabel: "Nemotron 3.5 Super VL (OpenRouter, free)",
    providerSlug: "openrouter",
    modeTag: "[smart]",
    sessionId: "01a22159",
    cwd: "D:/Mehhcode",
    userPrompt: "hi",
    thoughtSummary: "Thought for 1.7s (1 lines · Ctrl+T to expand)",
    thoughtExpandedLines: [
      "Workspace D:/Mehhcode ready; awaiting prompt or slash command.",
    ],
    assistantLines: ["Hi. How can I help you with the mehh workspace today?"],
    copyCommand: "mehh",
    thinkingStatus: "n/a",
    ctxPct: 1,
    usageSummary: "7.2k in / 64 out",
    costSummary: "$0.0000",
  },
  {
    id: "search",
    tabLabel: "Mehh Search",
    modelLabel: "Claude Sonnet 4.5",
    providerSlug: "anthropic",
    modeTag: "[smart]",
    sessionId: "4c9e10b2",
    cwd: "D:/Mehhcode",
    userPrompt: "check tokio JoinSet::abort_all cancellation behavior",
    thoughtSummary: "Thought for 1.2s (2 lines · Ctrl+T to expand)",
    thoughtExpandedLines: [
      "Dispatching embedded mehh-search engines under public-only destination policy.",
      "Deduplicating hits, preserving answers/corrections, memoizing 15m.",
    ],
    toolCalls: [
      {
        toolName: "web_search",
        argsSummary: '"tokio JoinSet abort_all"',
        meta: "Mehhsearch · 410ms",
        detail: "Public-only direct transport -> ranked hits (cached 15m)",
      },
    ],
    assistantLines: [
      "abort_all() schedules cancellation on all tasks; await join_next() until None to drain.",
    ],
    copyCommand: 'mehh -p "check tokio JoinSet::abort_all cancellation behavior"',
    thinkingStatus: "medium",
    ctxPct: 8,
    usageSummary: "9.4k in / 192 out",
    costSummary: "$0.0280",
  },
  {
    id: "lead_worker",
    tabLabel: "Lead / Worker",
    modelLabel: "Claude Sonnet 4.5",
    providerSlug: "anthropic",
    modeTag: "[smart]",
    sessionId: "9b20e4f7",
    cwd: "D:/Mehhcode",
    userPrompt: "tune BM25 tool_search weights and run crate tests",
    thoughtSummary: "Thought for 1.8s (2 lines · Ctrl+T to expand)",
    thoughtExpandedLines: [
      "Turns 0..1 [Lead]: claude-sonnet-4-5 set name=3x, schema=1x BM25 boost.",
      "Turns 2..3 [Worker]: gpt-4.1-mini edited tool_search.rs & ran cargo test.",
    ],
    toolCalls: [
      {
        toolName: "bash",
        argsSummary: '"cargo test -p mehh-coding-agent tool_search"',
        meta: "1.4s",
        detail: "test tool_search::tests::camel_and_snake_bm25 ... ok",
      },
    ],
    assistantLines: [
      "Lead planned in 2 turns; Worker applied edits and passed tests (0 rescues).",
    ],
    copyCommand:
      "mehh -m anthropic/claude-sonnet-4-5 --worker-model openai/gpt-4.1-mini --lead-turns 2",
    thinkingStatus: "medium",
    ctxPct: 18,
    usageSummary: "14.6k in / 380 out",
    costSummary: "$0.0089",
  },
]

export const SEARCH_PIPELINE_MODES: ReadonlyArray<SearchPipelineMode> = [
  {
    id: "rust_crates",
    label: "web_search",
    queryExample: '"tokio JoinSet abort_all"',
    stage1Sources: "Pruned Mehhsearch engine set (35 enabled names, 24 modules)",
    stage1Budget: "deep_pages=2 · URL dedupe · 16,000-char combined budget",
    stage2Enrich: "Answers, corrections, and capped degraded-source notes inline",
    routerChain: "15m query memoization (128 entries) + single-flight coalescing",
  },
  {
    id: "errors_tracebacks",
    label: "web_fetch",
    queryExample: '"https://docs.rs/tokio"',
    stage1Sources: "Public path via PageReader · private/test via local stage-1",
    stage1Budget: "Format-aware markdown/text/html + 1h cache + disk spill",
    stage2Enrich: "Operator-only JS renderer with mandatory Static fallback",
    routerChain: "Manual redirects with destination-policy check on every hop",
  },
  {
    id: "js_ts",
    label: "web_research",
    queryExample: '"compare tokio vs async-std cancellation"',
    stage1Sources: "Deterministic depth-2 research pipeline (LLM planner off)",
    stage1Budget: "16,000-token evidence budget · max_sources 1..=20",
    stage2Enrich: "Denied source hosts skipped with zero network hits",
    routerChain: "Quoted findings + sources + warnings rendered once to markdown",
  },
  {
    id: "failover",
    label: "Policy & Transport",
    queryExample: "WebProviderChoice::Mehhsearch",
    stage1Sources: "Direct-only HTTP transport (proxies cleared and ignored)",
    stage1Budget: "trust_engine_hosts=false · cache backend forced to memory",
    stage2Enrich: "Sub-resource fetches checked against destination policy",
    routerChain: "Legacy provider aliases canonicalize to \"mehhsearch\"",
  },
]

export const CONTEXT_ENGINE_TABS: ReadonlyArray<ContextEngineTab> = [
  {
    id: "bm25_tools",
    label: "BM25 Tool Search",
    sourceFile: "crates/mehh-coding-agent/src/tool_search.rs",
    summary:
      "Defers heavy MCP schemas and activates matches on demand via BM25.",
    codeLines: [
      "// Weights: tool.name = 3x, description + schema = 1x",
      "// Tokenizes CamelCase & snake_case -> dynamic_tools",
      'await tools.tool_search({ query: "postgres schema query", activate: true });',
    ],
    copyText:
      'await tools.tool_search({ query: "postgres schema query", activate: true });',
    copyLabel: "Copy BM25 tool_search call",
    footnote: "Prevents dozens of MCP schemas from crowding active context",
  },
  {
    id: "analyze_lead_worker",
    label: "Analyze & Lead/Worker",
    sourceFile: "crates/mehh-tools/src/analyze.rs · lead_worker.rs",
    summary:
      "Brace-aware symbol spans + Lead planning / Worker execution split.",
    codeLines: [
      "// Brace-aware spans for Rust, TS/JS, Python, Go",
      "mehh -m anthropic/claude-sonnet-4-5 \\",
      "  --worker-model openai/gpt-4.1-mini --lead-turns 2",
    ],
    copyText:
      "mehh -m anthropic/claude-sonnet-4-5 --worker-model openai/gpt-4.1-mini --lead-turns 2",
    copyLabel: "Copy Lead/Worker command",
    footnote: "Auto-grants a 2-turn Lead rescue window after >= 2 tool errors",
  },
]

export const ARCHITECTURE_LAYERS: ReadonlyArray<ArchitectureLayer> = [
  {
    layer: "L4",
    name: "Binary",
    crates: [{ name: "mehh-cli", role: "CLI flags, mode routing, bootstrap" }],
  },
  {
    layer: "L3",
    name: "Orchestrator",
    crates: [
      {
        name: "mehh-coding-agent",
        role: "JSONL v3 sessions, 30 slash commands, Lead/Worker, BM25",
      },
    ],
  },
  {
    layer: "L2",
    name: "Capabilities",
    crates: [
      {
        name: "mehh-tools",
        role: "Mehhsearch adapter (search/fetch/research), analyze, undo_edit, grep/bash",
      },
      { name: "mehh-search", role: "Embedded Mehhsearch engine (AGPL-3.0-or-later)" },
      { name: "mehh-mcp", role: "Local stdio MCP & resource meta-tools" },
    ],
  },
  {
    layer: "L1",
    name: "Core Loop",
    crates: [
      { name: "mehh-agent", role: "Turn loop, tool dispatch, steering" },
    ],
  },
  {
    layer: "L0",
    name: "Foundations",
    crates: [
      { name: "mehh-ai", role: "Streaming LLM adapters, catalog, OAuth" },
      {
        name: "mehh-tui",
        role: "Crossterm renderer, markdown, editor, PasteBurst",
      },
      { name: "mehh-execpolicy", role: "Shell tokenizer & prefix policy" },
      { name: "mehh-sandbox", role: "bwrap / Seatbelt sandbox & env scrub" },
    ],
  },
]

export const COMPANION_PROJECTS: ReadonlyArray<CompanionProject> = [
  {
    id: "kbrowser",
    index: "01",
    name: "Kbrowser",
    tagline: "Multi-tab Rust browser on Tauri & WebView2",
    summary:
      "Windows 10/11 (x64) browser in Rust + Tauri + WebView2 with Fluent 2 and Win11 Mica styling.",
    repoUrl: "https://github.com/karmavn/Kbrowser",
    stack: ["Rust", "Tauri", "WebView2", "Fluent 2 · Mica"],
    highlights: [
      "Chrome extensions via about:extensions or Chrome Web Store navbar button",
      "Optional history suggestions and tab session persistence across reboots",
      "CLI launch (Kbrowser.exe example.com) and DevTools via Ctrl+Shift+I",
    ],
    accentLabel: "Desktop Browser",
  },
  {
    id: "optimum-geogebra",
    index: "02",
    name: "Optimum-Geogebra",
    tagline: "Offline GeoGebra Classic + 3D Geometry MCP",
    summary:
      "Electron app bundling offline GeoGebra Classic (geogebra-offline/), Quick Rename, and a 3D pyramid MCP server.",
    repoUrl: "https://github.com/karmavn/Optimum-Geogebra",
    stack: ["Electron", "JavaScript", "MCP Server", "Offline Engine"],
    highlights: [
      "draw_pyramid supports triangle to trapezoid bases with SA/SO/SH altitudes",
      "geogebra_eval & geogebra_screenshot auto-launch the app and capture canvas views",
      "Right-click any canvas point for Quick Rename, 100% offline",
    ],
    accentLabel: "AI + Math Tooling",
  },
  {
    id: "karmalaucher",
    index: "03",
    name: "Karma Launcher",
    tagline: "Android 16 Launcher3 + Material 3 Expressive",
    summary:
      "Open-source Android launcher on Launcher3 & Lawnchair with Material 3 Expressive and a geometric \"K\" icon.",
    repoUrl: "https://github.com/karmavn/karmalaucher",
    stack: ["Java", "Android 16 Launcher3", "Material 3 Expressive"],
    highlights: [
      "5×5 workspace & drawer, Android 13+ Themed Icons, custom fonts",
      "At a Glance + Smartspacer widget and QuickSwitch on Android 15–16",
      "Automated APK builds via GitHub Releases and nightly.link",
    ],
    accentLabel: "Mobile Launcher",
  },
]
