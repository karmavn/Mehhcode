# Mehhcode

Mehhcode (`mehh`) is a Rust terminal coding agent CLI for software engineers, combining multi-provider LLM streaming, built-in codebase tools, MCP integration, and fail-closed execution governance.

## Core Capabilities

- **Multiple execution modes:** Run the interactive terminal UI (`mehh`), one-shot print mode (`mehh -p "..."` or piped stdin), or structured JSON output (`--mode json`).
- **Focused LLM provider support:** Stream via Anthropic (`anthropic-messages`), OpenAI / ChatGPT (`openai-responses`), OpenAI-compatible custom endpoints (`openai-completions` in `~/.mehh/agent/models.json`), and `faux` for offline testing, with OAuth login via `mehh --login <provider>`.
- **Built-in coding and web tools with undo:** Inspect workspaces, search web sources, and edit files with `read`, `write`, `edit`, `apply_patch`, `undo_edit`, `bash`, `grep`, `find`, `ls`, `analyze`, `web_search`, `web_fetch`, `web_research`, `todo`, `session_search`, `context_prune`, `memory_skill`, `subagent`, and opt-in `powershell` (selectable via `--tools` / `--exclude-tools`, with `web_search`, `web_fetch`, and `web_research` backed by the embedded `mehh-search` engine and configured via `settings.json`).
- **Fail-closed governance and sandboxing:** Enforce `smart_approve` (default), `approve`, `auto`, and `chat` permission modes, project trust gating for workspace-local configs, shell-aware prefix rules (`mehh-execpolicy`), secret environment variable scrubbing, and OS sandboxing (`bwrap` on Linux, Seatbelt `sandbox-exec` on macOS, restricted token + hardened Job Object on Windows).
- **Local stdio MCP and subagents:** Connect local stdio MCP servers (`mcp.json`), delegate tasks to subagents (`research`/`coding`/`review`), or split lead/worker models (`--worker-model`, `--lead-turns`).
- **Branching sessions and project context:** Persist JSONL v3 sessions with `-c`/`--continue`, `--resume`, `--fork`, `/tree`, `/compact`, and `--export`, while automatically discovering `AGENTS.md` / `CLAUDE.md`, `SKILL.md` skills, and prompt templates.

## Prerequisites & Requirements

| Requirement | Details | Notes |
| --- | --- | --- |
| Rust toolchain | Stable `rustc` and `cargo` (Edition 2021 root; Edition 2024 for `mehh-search`) | Required to build and install from source |
| Poppler (`pdftotext`, optional) | `pdftotext` binary in `PATH` | Runtime prerequisite for PDF text extraction in `mehh-search` (`web_fetch` / `web_research`) |
| Operating system | Linux, macOS, or Windows | Linux uses `bwrap` and macOS uses `sandbox-exec` for shell sandboxing; Windows enforces a restricted token (`LUA` + Low Integrity for `ReadOnly` non-PowerShell) and Job Object (`Partial`) plus secret env scrubbing |
| Provider credentials | API key env var (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`) or OAuth (`mehh --login openai`) | Not required for `--list-models` or `--provider faux` |
| `bwrap` (optional, Linux) | Bubblewrap binary in `PATH` | Enables user/mount/network namespace isolation for shell commands |

## Installation & Getting Started

Clone the repository and install the `mehh` binary from source:

```bash
git clone https://github.com/karmavn/Mehhcode.git
cd Mehhcode
cargo install --path crates/mehh-cli
```

Verify the installation offline:

```bash
mehh --version
mehh --list-models
```

Configure provider credentials via environment variables or stored credentials:

```bash
export ANTHROPIC_API_KEY="your-api-key"
# Or log in via OAuth (OpenAI) / save an API key to ~/.mehh/agent/auth.json:
mehh --login openai
mehh --login anthropic --api-key "your-api-key"
```

Common usage examples:

```bash
# Interactive TUI
mehh

# One-shot prompt with a specific provider/model
mehh -m openai/gpt-4.1 -p "Summarize crates/mehh-cli/src/main.rs"

# Pipe stdin together with a prompt
git diff | mehh -p "Review these changes"

# Continue the latest session or pick a saved session
mehh -c
mehh --resume

# Choose a permission mode
mehh --permission-mode smart_approve

# Emit structured JSON events in print mode
mehh --mode json -p "Summarize crates/mehh-cli/src/main.rs"
```

## Configuration

Global configuration files live under `~/.mehh/agent/`. Trusted workspaces may also load project-local files under `<project>/.mehh/` (project-local settings can only tighten permissions, never loosen them).

| File | Scope | Purpose |
| --- | --- | --- |
| `settings.json` | Global & project | Default provider/model, thinking level, theme, permission mode, compaction, and lead/worker settings |
| `auth.json` | Global only | Stored API keys and OAuth tokens (written with restricted file permissions) |
| `models.json` | Global only | Custom provider base URLs, headers, and model definitions |
| `mcp.json` | Global & project | Local stdio MCP server definitions and overrides |
| `permissions.json` | Global & project | Persisted `always_allow`, `ask_before`, and `never_allow` tool rules |

## Workspace Architecture

| Crate | Responsibility |
| --- | --- |
| `mehh-cli` | `mehh` CLI binary entrypoint and argument handling |
| `mehh-coding-agent` | Session lifecycle (JSONL v3), print/JSON modes, trust, permissions, subagents, skills, compaction |
| `mehh-interactive` | Terminal interactive TUI event loop, commands, modals, dock/markdown rendering |
| `mehh-agent` | Core agent turn loop, tool dispatch, steering/follow-up queues, cancellation |
| `mehh-ai` | Anthropic/OpenAI/faux LLM streaming adapters, built-in model catalog, OAuth, retry/overflow handling |
| `mehh-tools` | Built-in filesystem, search, web, analysis, undo, and shell tools |
| `mehh-tui` | Terminal UI primitives, markdown layout, editor, themes, and input handling (`crossterm`) |
| `mehh-mcp` | MCP client over local stdio transport and resource meta-tools |
| `mehh-execpolicy` | Shell command tokenizer and fail-closed prefix permission evaluator |
| `mehh-sandbox` | OS-level sandbox planning (`bwrap` / Seatbelt / Windows restricted token + Job Object) and secret env var scrubbing |
| `mehh-search` | Embedded Mehhsearch metasearch, direct page reader, and deterministic research pipeline (`AGPL-3.0-or-later`, edition 2024) |
| `mehh-test-support` | Shared test fixtures, env lock guards, and temporary directory helpers (`dev`/test crate) |

## Embedded Web Backend (Mehhsearch)

`web_search`, `web_fetch` (public path), and `web_research` run in-process on `crates/mehh-search` (rebranded from rustxng 0.70.1).

- **Providers & settings canonicalization:** `web.provider` accepts `"mehhsearch"` and `"disabled"`. Legacy spellings (`auto`, `mehh`, `exa`, `parallel`, `firecrawl`, `tavily`, `tinyfish`, `keenable`) remain serde aliases for `"mehhsearch"`, and saving `settings.json` rewrites them canonically to `"mehhsearch"`. `fetchFallback` is retired (ignored on load, dropped on save).
- **Policy & transport:** All engine calls, redirects, cache hits, research source pages, and JS-renderer sub-resources pass the destination-policy hook fail-closed. Search is always public-only regardless of `allowPrivateUrls`. Embedded transport is direct-only (configured and ambient proxy env vars are ignored).
- **Checker semantics & allowlist mode:** In `approve` mode, redirect hops fail closed if approval is required. In `web_research`, `ask_before` source pages are fetched without per-source prompts after the initial call is approved, while `never_allow` / denied sources are always skipped. In allowlist mode, search degrades to the allowlisted engines (full coverage requires allowlisting the ~35 enabled engine domains) and research source pages are equally allowlist-bound.
- **Fetch & renderer behavior:** Private/test `web_fetch` (`allowPrivateUrls: true`) uses the local hop-checked path and returns empty SPA shells as-is. On the public path, `web_fetch` and `web_research` source fetches check the initial URL and redirect hops against policy; optional JS rendering is configured **only** via the operator's `MEHHSEARCH_SETTINGS_PATH` (legacy alias `SEARXNG_SETTINGS_PATH`) and always falls back to `Static` on missing/failing renderers. PDF text extraction requires Poppler (`pdftotext`) on `PATH`.

### Development

```bash
cargo check
cargo clippy
cargo test -p mehh-cli
```

## License

Workspace crates are licensed under the [MIT License](LICENSE), except `crates/mehh-search`, which is licensed under `AGPL-3.0-or-later` (see `crates/mehh-search/LICENSE` and `crates/mehh-search/NOTICE`).
