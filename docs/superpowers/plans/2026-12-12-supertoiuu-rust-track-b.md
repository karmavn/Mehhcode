# Mehhcode Rust Track B (CLI/TUI Craft & Workflow Ergonomics) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Upgrade CLI/TUI accessibility (`NO_COLOR`/`TERM=dumb`, light-theme contrast), error recovery (`/retry`, semantic severity, typo guards, `"Did you mean ...?"`), and input/workflow ergonomics (grapheme/visual-wrap navigation, undo-safe `clear()`, scrubbed persistent history + `Ctrl+R`, complete `/skill:*` & template autocomplete, Kitty keyboard protocol) without breaking any Track A contract.

**Architecture:** Track B modifies UX and presentation strictly inside `mehh-tui`, `mehh-coding-agent/src/interactive/`, and `mehh-cli` human-facing paths. All machine-facing outputs (`--version`, `--list-models`, `-p` plain text, `--mode json`, `--mode rpc`) preserve their exact schemas, exit codes, and SHA-256 fingerprints (Gate #3), and existing `require_equals = true` / `NotACommand` contract tests remain green.

**Tech Stack:** Rust 2021 (`mehh-tui`, `mehh-coding-agent`, `mehh-cli`), `crossterm` 0.28, `clap` 4 (`derive`), `unicode-width`, `unicode-segmentation`, `pulldown-cmark` 0.12.

**Spec:** Live `supertoiuu` Pillars 2 & 3 audit @ commit `9ac0378` + `AGENTS.md`.

## Global Constraints

- Rust Edition 2021; Windows PowerShell 5.1 (`;` chaining, never `&&`; UTF-8 without BOM).
- Zero `.unwrap()`, `panic!()`, `todo!()`, `unimplemented!()`, `dbg!()`, or `await_holding_lock` in non-test production code (`Cargo.toml:53-57`).
- Preserve Track A machine contracts (`--version` `d08cd9a...`, `--list-models` `b97670a...`, faux minimal `5a6a28f...`, `--mode json` event sequence, `--mode rpc get_state` `e824144...`).
- Preserve `require_equals = true` on `-r`/`--resume` (pinned by `crates/mehh-cli/src/main.rs:970-973` and `crates/mehh-cli/src/lib.rs:954`) and preserve `handle_slash_command(...) == SlashCommandOutcome::NotACommand` for `/skill:*` and prompt templates (pinned by `crates/mehh-coding-agent/src/interactive/tests.rs:5298-5310`).
- Targeted checks only per task (`cargo check`, `cargo clippy --no-deps`, `cargo test -p <crate> --lib|--test <file>`).

## Review Focus

1. **`NO_COLOR=1` or `TERM=dumb` across Markdown, SelectList, and modals:** Rendering with `NO_COLOR=1` or `TERM=dumb` must strip all ANSI SGR escape codes across `Theme`, `SelectList`, and `render_markdown` links/headers without breaking column widths (`visible_width`) (Task 1).
2. **`mehh -r "prompt"` vs `mehh -r=abc123` vs non-TTY `--resume`:** Preserves `require_equals = true` while improving `--help` clarity (`-r[=<SESSION>]`) and printing actionable recovery instructions when a user passes an ambiguous/missing session ID or runs `--resume` non-interactively (Task 2).
3. **Slash typo vs `/skill:*`, prompt templates, filesystem paths, and `//escape`:** Typing `/modle` catches the typo locally with fuzzy suggestions without calling the LLM, while `/skill:<known>`, `/<template>`, `/usr/bin/env` (contains second `/`), and `//escaped` dispatch through normal turn preparation untouched (Task 3).
4. **Vietnamese NFD diacritics + wide CJK + soft-wrapped lines in `Editor`:** `CursorUp`/`CursorDown` must navigate visual wrapped rows when inside a long wrapped paragraph and preserve target display column without ever landing mid-grapheme cluster (Task 5).
5. **Sensitive input scrubbing before persistent prompt history:** Submitting `/login <provider> <api_key>` or `--api-key` strings must never be written to the disk prompt history file or surfaced by `Ctrl+R` search (Task 5).

---

### Task 1: `ColorProfile` (`NO_COLOR` / `TERM=dumb` / 16-256 Fallback) & Semantic Theme Cleanup

**Files:**
- Modify: `crates/mehh-tui/src/theme.rs:146-295`
- Modify: `crates/mehh-tui/src/components/basic.rs:54,135,232,264,267,276,734,779`
- Modify: `crates/mehh-tui/src/components/markdown.rs` (all ~25 hardcoded SGR sites: `74,79,123,130,204,212,231,272,276,415-421,480-485,547-573,676-736,905-928,956`)
- Modify: `crates/mehh-coding-agent/src/interactive/render.rs:234,252,442,447,2267,2281`

**Evidence:**
- `Theme::dark()` / `Theme::light()` (`theme.rs:149-208`) hardcode 24-bit RGB escapes (`\x1b[38;2;...m`) and `Theme::load` (`theme.rs:288-294`) ignores `NO_COLOR`, `TERM=dumb`, and `COLORTERM`.
- `Theme::light().thinking_text` (`theme.rs:193`) reuses dark-mode `\x1b[3;38;2;113;113;122m` (`162`).
- `basic.rs` (`54,135,232,264,267,276,734,779`), `markdown.rs` (~25 sites including `\x1b[0m`, `\x1b[1m`, `\x1b[2m`, `\x1b[3m`, `\x1b[9m`, `\x1b[1;36m`, `\x1b[22m`, `\x1b[23m`, `\x1b[4;34m`), and `render.rs` (`234,252,442,447,2267,2281`) hardcode raw SGR instead of reading `Theme` helpers / honoring `ColorProfile::None`.

**Consumers:**
- `crates/mehh-tui/src/components/{basic.rs,markdown.rs,editor.rs,settings_list.rs}`, `crates/mehh-coding-agent/src/interactive/render.rs`.

**Interfaces:**
- Produces: `pub enum ColorProfile { None, Ansi16, Ansi256, TrueColor }`, `ColorProfile::from_env()`, `Theme::with_color_profile(self, profile: ColorProfile) -> Self`, `Theme::reset(&self) -> &str`, `Theme::bold_open/close`, `italic_open/close`, `strike_open`, `dim_open`, `heading_sub`, `Theme::link(&self, text: &str) -> String` (`theme.md_link` aware).

- [ ] **Step 1: Write failing tests in `crates/mehh-tui/src/theme.rs` & `markdown.rs` / `basic.rs`**

1. `color_profile_respects_no_color_and_term_dumb` (testing `NO_COLOR=1`, `NO_COLOR=""` edge rule per no-color.org `non-empty`, `TERM=dumb`, `COLORTERM=truecolor`, guarded by `ENV_LOCK`).
2. `theme_with_color_profile_none_emits_zero_sgr_across_select_list_and_markdown`.
3. `light_theme_thinking_text_differs_from_dark_mode_for_bright_terminal_contrast`.

- [ ] **Step 2: Run targeted tests to verify failure**

Run: `cargo test -p mehh-tui --lib theme::tests::color_profile_respects`
Expected: FAIL (`ColorProfile` not yet defined).

- [ ] **Step 3: Implement `ColorProfile`, theme downsampling, light `thinking_text` contrast fix & SGR helper replacement**

1. Add `ColorProfile` (`from_env_vars(no_color: Option<&str>, term: Option<&str>, colorterm: Option<&str>)` for deterministic pure unit testing without global env mutation, plus `from_env()`).
2. Add `Theme::with_color_profile` stripping all SGR for `ColorProfile::None` (with `reset()` and `bold_open/close`, `italic_open/close`, `strike_open`, `dim_open`, `heading_sub` returning `""` when `ColorProfile::None` is active) and downsampling 24-bit RGB tokens to 256-color (`38;5;...`) / 16-color when `Ansi256` / `Ansi16` is selected.
3. Adjust `Theme::light().thinking_text` to a light-background-tuned muted gray (`\x1b[3;38;2;82;82;91m`) and replace ALL hardcoded `\x1b[...` SGR escapes in `basic.rs` (`54,135,232,264,267,276,734,779`), `markdown.rs` (~25 sites), and `render.rs` (`234,252,442,447,2267,2281`) with `Theme` helpers (plus a defensive `if theme.color_profile == ColorProfile::None { strip_ansi(...) }` boundary guard on `render_markdown` and `SelectList`).

- [ ] **Step 4: Run targeted tests & clippy**

Run: `cargo test -p mehh-tui --lib; cargo clippy --no-deps -p mehh-tui --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: All pass.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 1 diff**

---

### Task 2: CLI `--help` Grouping/Examples, `"Did you mean ...?"` Suggestions, `stderr` Interactive Prompts & `skipped_entries` Resume Warning

**Files:**
- Modify: `crates/mehh-cli/src/lib.rs:17-165,366-376`
- Modify: `crates/mehh-cli/src/main.rs:150-163,452,506-511,535-545,624-635`
- Modify: `crates/mehh-cli/src/bootstrap.rs:260-266,368`
- Modify: `crates/mehh-coding-agent/src/session/storage.rs:365-438`

**Evidence:**
- `CliArgs` (`lib.rs:17-165`) has 40+ flags with zero `help` docstrings, zero `help_heading`, and zero `after_help` examples (`mehh --help` prints bare flag names only).
- `parse_cli_mode` (`lib.rs:372`), `parse_thinking_level` (`main.rs:159`), `resolve_resume_path` (`main.rs:452`), `select_startup_model` (`bootstrap.rs:260`), and `--models` (`bootstrap.rs:368`) omit `"Did you mean ...?"` suggestions (can reuse fuzzy/edit-distance matching).
- `--login`/`--logout`/`prompt_session_selection` (`main.rs:506-511,624-635`) print interactive prompts to `stdout` instead of `stderr` (inconsistent with `trust.rs:317-321`).
- `SessionManager::skipped_entries()` (`storage.rs:365-438`) is silently ignored on `--resume`/`--continue`/`/resume`.

**Consumers:**
- `crates/mehh-cli/src/{main.rs,bootstrap.rs,lib.rs}`, `crates/mehh-cli/tests/workspace_guardrails.rs`.

**Interfaces:**
- Produces: `suggest_closest(needle: &str, candidates: &[&str]) -> Option<&str>` (or `mehh_tui::fuzzy` helper), categorized `CliArgs` help headings + `after_help`, `eprintln!` warning when `sm.skipped_entries() > 0`.

- [ ] **Step 1: Write failing tests**

1. In `crates/mehh-cli/src/lib.rs` tests: `cli_help_renders_grouped_headings_and_resume_equals_examples`, `parse_cli_mode_suggests_closest_match`.
2. In `crates/mehh-cli/src/main.rs` tests: `parse_thinking_level_and_resolve_resume_path_suggest_closest_match`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-cli --lib cli_help_renders_grouped; cargo test -p mehh-cli --bin mehh parse_thinking_level_and_resolve_resume`
Expected: FAIL.

- [ ] **Step 3: Implement categorized `--help`, suggestions, `stderr` prompt alignment & `skipped_entries` warning**

1. Annotate `CliArgs` (`lib.rs:17-165`) with concise `#[arg(..., help = "...", help_heading = "...")]` groups (`Session`, `Model & Provider`, `Tools & MCP`, `Sandbox & Permissions`, `Output & Automation`) and `#[command(..., after_help = "...")]` showing concrete `-r=<SESSION>`, `-p`, `--mode json`, and OpenRouter/Anthropic examples — preserving all flag names, short flags, defaults, and `require_equals = true` on `resume`.
2. Add bounded Levenshtein/Damerau-Levenshtein helper (`suggest_closest`, max edit distance 2–3) and append `"Did you mean '...'?"` to `parse_cli_mode`, `parse_thinking_level`, `resolve_resume_path`, `select_startup_model`, and `--models` warnings.
3. Move interactive prompts/progress (`prompt_session_selection` at `main.rs:506-511` and `--login` prompt callback at `main.rs:624`) to `eprintln!` / `io::stderr()` (keeping final `--login`/`--logout` confirmation lines `626,632,634` documented cleanly and matching CLI tests), and emit `eprintln!("Warning: skipped {} malformed line(s) in session file", sm.skipped_entries())` when `sm.skipped_entries() > 0` in `resolve_session_manager`.

- [ ] **Step 4: Run targeted tests, clippy & verify Track A SHA-256 unchanged**

Run: `cargo test -p mehh-cli --lib; cargo test -p mehh-cli --bin mehh; cargo clippy --no-deps -p mehh-cli -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: All pass; `--version`, `--list-models`, faux text, `--mode rpc get_state` SHA-256 unchanged.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 2 diff**

---

### Task 3: TUI 5-State Polish (`SystemSeverity` Styling, `/retry` + 401/429 Hints, Unknown `/typo` Guard, Non-Silent Autocomplete/Empty States)

**Files:**
- Modify: `crates/mehh-coding-agent/src/interactive/state.rs:25-110,780-810`
- Modify: `crates/mehh-coding-agent/src/interactive/render.rs:1450-1500,2330-2345`
- Modify: `crates/mehh-coding-agent/src/interactive/events/mod.rs:1420-1485`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:15-35,740-750,1070-1085`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/{mod.rs:1080-1090,1230-1240,1425-1435,auth.rs:725-735,autocomplete.rs:760-900}`
- Test: `crates/mehh-coding-agent/src/interactive/tests.rs`

**Evidence:**
- `render.rs:2334-2340` renders all `TranscriptItem::System` rows in `theme.dim`, hiding real errors (`"Provider error: ..."`, `"Agent turn failed: ..."`) inside long transcripts.
- `events/mod.rs:1421` forwards `SlashCommandOutcome::NotACommand` straight to the LLM even on `/modle` typos (`interactive/tests.rs:5298-5310` pins `handle_slash_command` returning `NotACommand` for skills/templates, so unknown-command typo guard MUST live in `events/mod.rs` *after* skill/template/path/escape checks!).
- `autocomplete.rs:766-768,858-894` silently clears autocomplete on cold `@file` cache or 0 matches; `/tools` (`commands/mod.rs:1083-1087`) renders `"Active tools (0): "`.
- `bootstrap_session` deferred MCP connect (Track A Task 2) needs visible `"Connecting MCP servers..."` status pill in `render.rs:1479-1487`.

**Consumers:**
- `crates/mehh-coding-agent/src/interactive/{render.rs,state.rs,events/mod.rs,events/signals.rs,commands/mod.rs,commands/auth.rs,commands/autocomplete.rs,tests.rs}`.

**Interfaces:**
- Produces: `SystemSeverity` (`Info`, `Success`, `Warning`, `Error`) + `TranscriptItem::SystemStyled { severity: SystemSeverity, text: String }` (or keep `TranscriptItem::System(String)` and prefix classification so all 219 existing `interactive/tests.rs` assertions on `TranscriptItem::System(_)` continue compiling untouched!); `SlashCommandOutcome::RetryLastPrompt` + `/retry` in `BUILTIN_SLASH_COMMANDS`; `state.mcp_connecting: bool` banner indicator (coordinated with Track A Task 2).

- [ ] **Step 1: Write failing tests in `crates/mehh-coding-agent/src/interactive/tests.rs`**

1. `system_error_renders_with_error_color_and_401_429_recovery_hint`
2. `retry_command_replays_last_prompt_and_reports_empty_when_none`
3. `unknown_single_slash_typo_warns_locally_while_skills_templates_paths_and_double_slash_pass`
4. `tools_command_renders_clean_empty_state_when_zero_tools`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib interactive::tests::retry_command_replays`
Expected: FAIL.

- [ ] **Step 3: Implement `SystemNotice` / severity styling, `/retry`, `events/mod.rs` `/typo` guard, MCP connecting pill & empty-state feedback**

1. Keep `TranscriptItem::System(String)` compatible with existing tests while routing explicit error/warning/success notices (or classifying `"Provider error:"`, `"Agent turn failed:"`, `"Error:"` in `render_system_item`) to `theme.error` / `theme.warning` / `theme.success`, appending actionable hints on 401/auth (`"Run /connect or /login, then /retry"`) and 429/rate-limit (`"Wait briefly, then run /retry"`).
2. Add `/retry` to `BUILTIN_SLASH_COMMANDS` and `match cmd` in `handle_slash_command` (keeping both in lockstep for `anti_drift_guardrails:2585`), returning `SlashCommandOutcome::RetryLastPrompt`; in `events/mod.rs`, handle `RetryLastPrompt` by replaying `state.last_prompt_content` / `last_prompt_text` via `start_turn_preparation` or pushing `"Nothing to retry yet."`.
3. In `events/mod.rs:1421` (`NotACommand` branch): extract `let cmd_token = trimmed.split_whitespace().next().unwrap_or("");`. If `trimmed.starts_with("//")`, strip exactly one leading `/` before sending to the LLM (pinned with unit test `"//foo"` -> `"/foo"`). Otherwise if `trimmed.starts_with('/')`, `cmd_token[1..]` contains no `'/'` (so `/usr/bin/env` passes through while `/modle src/main.rs` is caught), and it does not match an active `/skill:<name>` or prompt template, stop submission, preserve editor or show `TranscriptItem::System` with `"Unknown command '/...'. Did you mean '/...'? (Prefix with // to send literally)"`.
4. Add `"Did you mean ...?"` to `/model <unknown>`, `/login <unknown>`, `/mcp <unknown>`; format `/tools` 0-count cleanly (`"No active tools."`); show `"MCP connecting..."` in footer/status while `state.mcp_connecting` is true; show subtle `"Indexing files..."` / `"No matches"` status item in `autocomplete.rs` instead of silent clear.

- [ ] **Step 4: Run targeted tests & clippy**

Run: `cargo test -p mehh-coding-agent --lib interactive::tests; cargo test -p mehh-coding-agent --test test_tui_headless_e2e; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: All pass.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 3 diff**

---

### Task 4: Complete Slash Autocomplete (`/skill:*`, Templates, `/model`, `/resume`, `/tree`, `/sandbox backend`) & `/help`/`hotkeys` Sync

**Files:**
- Modify: `crates/mehh-coding-agent/src/interactive/commands/autocomplete.rs:499-555,739-764`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/mod.rs:503-532,608-615`
- Test: `crates/mehh-coding-agent/src/interactive/tests.rs`

**Evidence:**
- `rpc/mod.rs:428-441` exposes `session.prompt_templates()` and `skill:<name>` in `get_commands`, whereas `autocomplete.rs:739-764` only scans `BUILTIN_SLASH_COMMANDS`.
- `slash_argument_candidates_cached` (`autocomplete.rs:499-555`) omits `/model <id>`, `/resume <id>`, `/tree <id>`, and `/sandbox backend`.
- `/help` (`commands/mod.rs:608-615`) and `format_hotkeys` (`commands/mod.rs:503-532`) omit active bindings (`Ctrl+J`, `Ctrl+W`, `Ctrl+K`, `Ctrl+U`, `Ctrl+Y`, `Alt+P`/`N`).

**Consumers:**
- `crates/mehh-coding-agent/src/interactive/commands/{autocomplete.rs,mod.rs}`, `events/input.rs`, `interactive/tests.rs`.

**Interfaces:**
- Consumes: `AgentSession::skills()`, `AgentSession::prompt_templates()`, `ModelRegistry`, `list_sessions`.
- Produces: Extended `slash_command_candidates_with_session(...)` and `slash_argument_candidates_cached(...)` covering skills, templates, `/model`, `/resume`, `/tree`, `/sandbox backend`.

- [ ] **Step 1: Write failing tests in `crates/mehh-coding-agent/src/interactive/tests.rs`**

1. `slash_autocomplete_includes_loaded_skills_and_prompt_templates`
2. `slash_argument_autocomplete_completes_model_ids_and_sandbox_backend`
3. `help_and_hotkeys_list_kill_ring_and_newline_bindings`

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-coding-agent --lib interactive::tests::slash_autocomplete_includes_loaded_skills`
Expected: FAIL.

- [ ] **Step 3: Wire skills/templates & argument completions + sync `/help` & `format_hotkeys`**

1. Extend slash command candidate builder with `session.skills` (`skill:<name>` + description) and `session.prompt_templates` (`<name>` + description) alongside `BUILTIN_SLASH_COMMANDS`.
2. Extend `slash_argument_candidates_cached` for `/model` (cached registry model slugs), `/resume` (cached session IDs/labels), `/tree` (active entry IDs), and `/sandbox backend` (`auto`, `native`, `none`).
3. Update `/help` and `format_hotkeys` to document `Ctrl+J` / `Alt+Enter`, `Ctrl+W`, `Ctrl+K`, `Ctrl+U`, `Ctrl+Y`, `Alt+P`/`N`, and `/retry`.

- [ ] **Step 4: Run targeted tests & clippy**

Run: `cargo test -p mehh-coding-agent --lib interactive::tests; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings`
Expected: All pass.

- [ ] **Step 5: Run `/requesting-code-review` gate on Task 4 diff**

---

### Task 5: Editor Visual-Wrap/Grapheme `CursorUp`/`CursorDown`, Undo-Safe `clear()`, Scrubbed Persistent History + `Ctrl+R`, Kitty Keyboard Protocol & Width-Aware Truncation

**Files:**
- Modify: `crates/mehh-tui/src/components/editor.rs:412,656,1240-1272,1456-1463`
- Modify: `crates/mehh-tui/src/keys.rs:317-386`
- Modify: `crates/mehh-tui/src/tui.rs:33-58`
- Modify: `crates/mehh-coding-agent/src/interactive/events/input.rs:1290-1299`
- Modify: `crates/mehh-coding-agent/src/interactive/render.rs:1272`
- Modify: `crates/mehh-coding-agent/src/interactive/commands/mod.rs:446-448`

**Evidence:**
- `editor.rs:1240-1272` steps logical `self.lines` only (ignoring soft-wrapped rows) and clamps `self.cursor_col` by `.chars().count()` (can land inside NFD Vietnamese diacritic clusters or drift horizontally across CJK wide chars).
- `editor.rs:1456-1463` (`TuiAction::Interrupt`) calls `self.clear()`, which runs `self.undo_stack.clear()` (`656`), making accidental `Esc`/`Ctrl+C` permanently undoable.
- `Editor::history` (`412`) is in-memory only and lacks `Ctrl+R` reverse search (`keys.rs`).
- `CrosstermTerminal::new` (`tui.rs:33-58`) does not push Kitty `KeyboardEnhancementFlags` when supported; `/resume` (`commands/mod.rs:446-448`) and header (`render.rs:1272`) truncate by `.chars().take(N)` instead of `truncate_to_width`.

**Consumers:**
- `crates/mehh-tui/src/{components/editor.rs,keys.rs,tui.rs}`, `crates/mehh-coding-agent/src/interactive/{events/input.rs,events/mod.rs,render.rs,commands/mod.rs}`.

**Interfaces:**
- Produces: `TuiAction::HistorySearch` (`Ctrl+R`), `Editor::set_history(Vec<String>)` / `Editor::clear_preserving_undo()`, `Editor::preferred_display_col: Option<usize>` + visual-wrap/grapheme vertical navigation, `pub(in crate::interactive) fn is_sensitive_prompt_entry(entry: &str) -> bool`, `load_prompt_history` / `append_prompt_history` (restricted atomic write, scrubbed via `is_sensitive_prompt_entry`), `CrosstermTerminal::keyboard_enhancement_pushed: bool` with conditional `PushKeyboardEnhancementFlags` + `PopKeyboardEnhancementFlags` in `Drop`.

- [ ] **Step 1: Write failing tests**

1. In `crates/mehh-tui/src/components/editor.rs` tests:
   - `cursor_up_down_respects_vietnamese_nfd_graphemes_and_cjk_display_columns`
   - `cursor_up_down_navigates_soft_wrapped_rows_within_long_line`
   - `interrupt_clear_preserves_undo_snapshot_for_ctrl_z_recovery`
   - `ctrl_r_history_search_filters_and_accepts_previous_prompt`
2. In `crates/mehh-coding-agent/src/interactive/tests.rs`: `prompt_history_persists_across_sessions_and_scrubs_login_secrets`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-tui --lib components::editor::tests::cursor_up_down_respects_vietnamese`
Expected: FAIL.

- [ ] **Step 3: Implement grapheme/wrap vertical cursor nav, undo-safe `clear()`, persistent scrubbed history + `Ctrl+R`, Kitty flags & width-aware truncation**

1. In `editor.rs`: compute visual wrapped row chunks (matching `wrap_text_with_ansi` / `last_render_width`) and target display column (`preferred_display_col`); map target display column back to the nearest **grapheme cluster boundary** using `unicode_segmentation` + `unicode_width`, never splitting combining marks.
2. In `editor.rs`: change `TuiAction::Interrupt` to push the current non-empty buffer onto `undo_stack` before resetting lines/cursor (new `clear_preserving_undo()`), so `Ctrl+Z` recovers an accidentally cleared draft; keep `clear()` wiping `undo_stack` only after actual prompt submission.
3. Add `TuiAction::HistorySearch` (`Ctrl+R` in `keys.rs`) + inline reverse-search mode in `Editor`; extract `pub(in crate::interactive) fn is_sensitive_prompt_entry(entry: &str) -> bool` matching `/login `, `/connect `, `--api-key`, and common secret prefixes (`sk-`, `sk-ant-`, `AIza`, `ghp_`, `Bearer `), used by both `scrub_sensitive_submission` and `~/.mehh/agent/history.jsonl` disk persistence (capped at 500 entries, restricted `0600`/DACL atomic write).
4. In `tui.rs:29-82`: add `keyboard_enhancement_pushed: bool` to `CrosstermTerminal`, gate `crossterm::terminal::supports_keyboard_enhancement()` behind `#[cfg(not(windows))]` and `TERM != "dumb"`, push `DISAMBIGUATE_ESCAPE_CODES` only when `Ok(true)`, and pop in `Drop` only when `keyboard_enhancement_pushed` is `true`.
5. Replace `.chars().take(50)` (`commands/mod.rs:446-448`) and `.chars().take(16)` (`render.rs:1272`) with 4-arg `mehh_tui::truncate_to_width(&clean, width, "…", false)`.

- [ ] **Step 4: Run targeted tests, clippy, guardrails & Track A contract verification**

Run: `cargo test -p mehh-tui --lib; cargo test -p mehh-coding-agent --lib interactive::tests; cargo test -p mehh-coding-agent --test test_tui_headless_e2e; cargo test -p mehh-cli --test workspace_guardrails --test anti_drift_guardrails --test wiring_contracts; cargo clippy --no-deps -p mehh-tui -p mehh-coding-agent -p mehh-cli -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: All pass; all Track A SHA-256 contract hashes remain identical.

- [ ] **Step 5: Run final `/requesting-code-review` across Track B**
