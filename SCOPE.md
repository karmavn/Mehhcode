# Mehhcode v0.1 Scope

## In Scope (v0.1)
- **Surfaces:** TUI (`mehh-tui` + `mehh-interactive`) and Print mode (`-p`, `text` / `json`).
- **Providers:** Anthropic (`anthropic-messages`), OpenAI/ChatGPT (`openai-responses` + `openai-completions` for OpenAI-compatible custom endpoints), and `faux` (offline testing).
- **Subagent:** `SubagentTool`, `SubagentControl`, `subagent_lifecycle`, batch scratchpad, `research`/`coding`/`review` modes, lead/worker.
- **Web:** `web_search`, `web_fetch`, `web_research` backed by in-process `mehh-search` (AGPL-3.0-or-later; direct-only transport, destination-policy hook, public-only search, retired `fetchFallback`, operator-only renderer with `Static` fallback), `UrlPolicyChecker`, redirect guard, sandbox network policy, and `session_search` spill search.
- **Core Tools & Workspace:** `read`, `write`, `edit`, `apply_patch`, `undo_edit`, `bash`, `powershell`, `grep`, `find`, `ls`, `analyze`, `todo`/`MOIM.md`, `session_search`, `context_prune`, `memory_skill`, `skills`, `prompt_templates`.
- **Security, Sandbox & Session:** `tool_inspection`, `permissions`, `trust`, `mehh-sandbox`, `mehh-execpolicy`, session JSONL v3.
- **MCP:** Local **stdio** transport only (`mehh-mcp` + `mcp_manager`).

## Out of Scope (Pruned for v0.1; preserved on tag `pre-prune`)
- Codemode (`crates/mehh-codemode`, `rquickjs`, `--codemode`).
- RPC mode (`--mode rpc`, `rpc/`, `CliMode::Rpc`, `test_subagent_rpc.rs`, RPC parity tests).
- Non-target providers: Bedrock, Azure OpenAI, Google/Gemini/Vertex, Mistral, GitHub Copilot.
- MCP HTTP transport & MCP OAuth.
- Dead pre-1.0 CLI flags and UI knobs (`CliArgs::skills`, `CliArgs::prompt_templates`, `ClickAction::OpenThinkingPicker`).
