# Mehhcode

Mehhcode (`mehh`) is a Rust terminal coding agent CLI for software engineers, combining multi-provider LLM streaming, built-in codebase tools, MCP integration, and sandboxed execution governance (`sandbox.strict: true` for fail-closed OS enforcement).

## Coding workflows

Choose a workflow on startup. Use `/workflow` to inspect the active profile, tools and review status.

| CLI choice | Behavior |
| --- | --- |
| `--workflow default` | Existing session behavior |
| `--workflow code` | Repository queries, handoff evidence and verification reminders in Guided mode |
| `--workflow economy` | Use the selected model without switching to a worker |
| `--workflow adaptive` | Request a review for three changed code files or a failed check followed by an edit and rerun |
| `--workflow deep` | Request a review for a code change. Add `--survey` to request an initial investigation suggestion |

Automatic review requires a trusted Guided session, a distinct configured worker and permission to use `subagent`. The worker receives a bounded text request without tools. Automatic review can incur provider charges. Use `/session` to inspect costs and coverage. Incomplete usage and unknown prices prevent an exact total.

Define named workflows in the global `~/.mehh/agent/settings.json`. Replace the example model IDs with registered models, then run `mehh --workflow rust-review`. The CLI model options take priority; pass both `--provider` and `--model` together when overriding a named workflow's `lead`. Automatic cross-provider routing requires an explicit `allowedProviderPairs` entry such as `team>local`.

```json
{
  "workflows": {
    "rust-review": {
      "base": "adaptive",
      "lead": "team/main",
      "worker": "team/reviewer",
      "maxExtraCalls": 1,
      "maxOutputTokensPerCall": 1024,
      "timeoutSeconds": 30,
      "allowedTools": ["read", "grep", "analyze", "edit", "bash", "subagent"]
    }
  }
}
```

Use `/workflow` to inspect the selected models, tool access and review limits. Reloading can tighten these limits. Start a new session to change the preset, switch its models or expand access.

Minimal keeps its existing behavior. Use `/session` to see direct test evidence separately from Level 1 checks. Interrupted and background commands provide no test verdict. Benchmark builds only support the default workflow.

## Live terminal controls

Start `mehh` with an empty session to see MehhCat. Use a terminal of at least 52 columns and 17 rows for the pixel logo, or 80 columns for the side-by-side shortcuts. The mascot blinks, flicks an ear and falls asleep after about 21 seconds. Typing wakes it up. During a conversation the compact face follows the current activity.

Open `/theme` to preview `dark`, `light`, `catppuccin-mocha`, `tokyo-night`, `dracula`, `nord`, `gruvbox` or `oled-black`. Terminal background and color support affect the result. Set `NO_COLOR=1` for a monochrome terminal.

- Press `Alt+I` or type `/inspect` to open the inspector. It sits beside the conversation from 120 columns and fills narrower terminals. Switch tabs with Tab, arrow keys or a click. Use `+` and `-` to resize the side pane and Esc to return to the draft.
- **Agents** lists live subagents first. Select one with ↑/↓ (or `j`/`k`) and press Enter, or click its row, to see its task and up to 32 recent tool calls with their targets and status. Scroll with ↑/↓ (or `j`/`k`), press Esc or Enter to return, and press `q` to close the inspector. This activity is kept in the current chat view and is unavailable when reopening a saved session. Press `Alt+J` to manage live jobs. **Info** shows the session, working directory, sandbox and usage.
- **Files** lists successful file operations in the current transcript, newest first. Use ↑/↓ and Enter to review an operation. **Diff** opens directly with `/diff`, including while a turn is running. Use `[` and `]` to move between changes, ↑/↓ or Page Up/Down to scroll, and Enter to return to Files. A multi-file patch is one operation. A write without a recorded diff can show the submitted text if available. These views cover retained tool history and exclude unrelated Git changes.
- The compact activity rail appears automatically for active jobs or changes in the current turn from 120 columns, and for ordinary chat from 140. Click a changed file for its latest operation. Use `Alt+L` to toggle the rail, or `/rail auto`, `/rail on` and `/rail off` to set its behavior for this run.
- Three or more consecutive successful reads and searches fold into a summary. Press `Alt+O` to expand or fold groups, tool previews and diffs. Press `Ctrl+T` to toggle reasoning and `/hotkeys` to list the current shortcuts.
- Type `/` to browse commands. Use `/find text` to show the six most recent matching lines from visible chat messages and tool previews. This excludes hidden thoughts.
- Use `/copy` for the last nonempty reply or `/copy code 2` for its second complete fenced code block. Numbering starts at one.
- Use `/sessions` to filter available sessions by project or prompt. The estimate sums reported assistant costs across saved branches and can be incomplete. Missing prices show as `cost n/a`.
- A staged PNG shows its dimensions. A trailing `@path` previews the file reference without opening it. Terminals with focus reporting and bell support can notify you when a turn ends in the background.
- Open `/jobs` or press `Alt+J`. Enter shows details, `s` steers a child, `x` asks before stopping the selected job, and Esc returns to the draft.
- Press `b` and confirm to move a shell into the background where supported. This requires a verified active read-only sandbox. Windows partial isolation keeps shells in the foreground. At most two run in the background. The original timeout still applies.
- Use `/queue` and `/queue cancel ID` to inspect and cancel pending input. Approval takes priority over the inspector. File requests can show a bounded preview from the proposed edit, patch or write. Enter confirms the selected option, `y` allows once and Esc denies. Press `g` to type guidance. Enter then denies and sends the guidance. Esc returns to the approval.
- Use `/undo --preview` before `/undo` to check for external edits. Only the last recorded edit transaction in the current session is covered. Shell effects remain on disk.

For GLM, configure a separate provider in global `models.json` with `api` set to `openai-completions`. Use the compatible base URL issued for your Coding Plan or the regular API endpoint for pay-as-you-go access. Select that provider in `/connect` and use its own credential. Set explicit token limits and prices when your deployment differs from the family defaults.

## Core Capabilities

- **Multiple execution modes:** Run the interactive terminal UI (`mehh`), one-shot print mode (`mehh -p "..."` or piped stdin), or structured JSON output (`--mode json`).
- **Focused LLM provider support:** Stream via Anthropic (`anthropic-messages`), OpenAI / ChatGPT (`openai-responses`), OpenAI-compatible custom endpoints (`openai-completions` in `~/.mehh/agent/models.json`), and `faux` for offline testing, with OAuth login via `mehh --login <provider>`.
- **Built-in coding and web tools with undo:** Inspect workspaces, search web sources, and edit files with `read`, `write`, `edit`, `apply_patch`, `undo_edit`, `bash`, `grep`, `find`, `ls`, `analyze`, `web_search`, `web_fetch`, `web_research`, `todo`, `session_search`, `context_prune`, `memory_skill`, `subagent`, and opt-in `powershell` (selectable via `--tools` / `--exclude-tools`, with `web_search`, `web_fetch`, and `web_research` backed by the embedded `mehh-search` engine and configured via `settings.json`).
- **Governance and sandboxing:** Enforce `smart_approve` (default), `approve`, `auto`, and `chat` permission modes, project trust gating for workspace-local configs, shell-aware prefix rules (`mehh-execpolicy`), secret environment variable scrubbing, and OS sandboxing (`bwrap` on Linux, Seatbelt `sandbox-exec` on macOS, restricted token + hardened Job Object on Windows; defaults emit `[sandbox degraded: ...]` when unavailable — set `sandbox.strict: true` to fail closed).
- **Local stdio MCP and subagents:** Connect local stdio MCP servers (`mcp.json`), delegate tasks to subagents (`research`/`coding`/`review`), or split lead/worker models (`--worker-model`, `--lead-turns`).
- **Branching sessions and project context:** Persist JSONL v3 sessions with `-c`/`--continue`, `--resume`, `--fork`, `/tree`, `/compact`, and `--export`, while automatically discovering `AGENTS.md` / `CLAUDE.md`, `SKILL.md` skills, and prompt templates.

## Prerequisites & Requirements

| Requirement | Details | Notes |
| --- | --- | --- |
| Rust toolchain | Rust 1.101.0 via [rust-toolchain.toml](rust-toolchain.toml) | Required to build and install from source |
| Poppler (`pdftotext`, optional) | [Isolated PDF extraction](#pdf-extraction) | Runtime prerequisite for PDF text extraction in `mehh-search` (`web_fetch` / `web_research`) |
| Operating system | Linux, macOS, or Windows | Linux uses `bwrap` and macOS uses `sandbox-exec` for shell sandboxing; Windows enforces a restricted token (`LUA` + Low Integrity for `ReadOnly` non-PowerShell) and Job Object (`Partial`) plus secret env scrubbing |
| Provider credentials | API key env var (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`) or OAuth (`mehh --login openai`) | Not required for `--list-models` or `--provider faux` |
| `bwrap` (optional, Linux) | Bubblewrap binary in `PATH` | Enables user/mount/network namespace isolation for shell commands |

## Installation & Getting Started

Clone the repository and install the `mehh` binary from source:

```bash
git clone https://github.com/karmavn/Mehhcode.git
cd Mehhcode
cargo install --locked --path crates/mehh-cli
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

### CLI behavior

- Use `--no-builtin-tools` for MCP only, `--no-mcp` for built-ins only, or `--no-tools` to disable both. An explicit `--tools` list restricts both groups. For example, `--tools read,mcp__probe__ping` exposes the built-in reader and a configured MCP server's ping tool. Exclusions and workflow limits still apply.
- `--system-prompt` accepts text or an existing UTF-8 file up to 1 MiB. Use `--system-prompt @rules.md` to require a file, or `--system-prompt text:rules.md` for literal text. File reads follow the attachment path policy.
- `--session-id ID` reopens an exact match or creates a session if none exists. For duplicate IDs from older versions, select the file with `--session PATH`. After resuming, `/retry` reuses the saved user message on the active branch without expanding templates or reading attachments again.
- `--no-session` disables saved sessions, the session search tool and persistent prompt history. File edits, settings, and audit logs are separate. `--no-themes` starts with built-in dark and limits the picker to built-in presets.
- An unknown explicit `--worker-model` stops startup. An unknown default worker in settings produces a warning. Deep survey and review support keyless loopback endpoints under the usual workflow permissions.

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
- **Fetch & renderer behavior:** Private/test `web_fetch` (`allowPrivateUrls: true`) uses the local hop-checked path and returns empty SPA shells as-is. On the public path, `web_fetch` and `web_research` source fetches check the initial URL and redirect hops against policy; optional JS rendering is configured **only** via the operator's `MEHHSEARCH_SETTINGS_PATH` (legacy alias `SEARXNG_SETTINGS_PATH`) and always falls back to `Static` on missing/failing renderers. See [PDF extraction](#pdf-extraction) for sandbox requirements.

### PDF extraction

On Linux, install Bubblewrap (`bwrap`) in `/usr/bin`, `/bin`, or `/usr/local/bin` and Poppler (`pdftotext`) under `/usr` (or `/usr/local/bin`). The host must permit unprivileged user namespaces. On macOS, install Homebrew Poppler and ensure `/usr/bin/sandbox-exec` is available. The built-in launchers restrict file access and network access. A failed launch stops extraction.

On Windows or systems without these launchers, PDF extraction requires an operator-supplied sandbox wrapper. Set `MEHH_PDF_LAUNCHER` to its absolute path in the parent environment. The wrapper receives `-enc UTF-8 - -`, reads the PDF from stdin and writes UTF-8 to stdout. It replaces the built-in sandbox. On Windows the launcher environment clears `TEMP`, `TMP`, and `PATH` (retaining `SystemRoot` and `LANG=C`), so custom wrappers must not depend on them. Only use a trusted wrapper that isolates Poppler from credentials, project files and the network. Other web content works without PDF support.

### Configuration updates

Unknown fields in `settings.json` (including `web`, `verifyTimeouts`, and `sandbox`) or `models.json` (including provider and model entries) produce a configuration error. Correct the named field before saving from the TUI. For example, use `{"sandbox":{"strict":true}}` to fail closed when no full OS sandbox backend is available.

### Development

See [Contributing](CONTRIBUTING.md) for checks and release instructions, [Security](SECURITY.md) for private reports and the [Changelog](CHANGELOG.md) for changes.

## License

The **combined mehh executable is distributed under AGPL-3.0-or-later** because it embeds [mehh-search](crates/mehh-search/NOTICE). The original [MIT terms](LICENSE) continue to apply to the MIT source components. The CLI manifest records both sets of terms.

When redistributing the combined executable, retain both licenses and notices and provide the corresponding source for the exact build, including build scripts. See [AGPL sections 6 and 13](crates/mehh-search/LICENSE) for object code distribution and remote user access to modified versions. Release bundles include source and build instructions. From the extracted source directory (with crates.io access to fetch locked dependencies), run `cargo build --locked --release -p mehh-cli --bin mehh`.
