# Development Rules

## Conversational Style

- Keep answers short and concise
- No emojis in commits, issues, PR comments, or code
- No fluff or cheerful filler text (e.g., "Thanks @user" not "Thanks so much @user!")
- Technical prose only, be direct
- When proposing choices or trade-offs, lead with one recommended option in plain user-impact terms (what improves or breaks) before technical details.
- Use concise, clear, simple language. Define internal domain or repo-specific jargon before using it (do not explain standard Rust or Git terms).
- Explain non-trivial designs and problems as: problem, concrete example or short trace, then solution. State why the solution is necessary and distinguish it from optional complexity.
- Prefer concrete behavior and small illustrations over abstract summaries, dense terminology, or unexplained lists of changes.
- When the user asks a question, answer it first before making edits or running implementation commands.
- When responding to user feedback or an analysis, explicitly say whether you agree or disagree before saying what you changed.

## Code Quality

- Read target source files in full before wide-ranging changes, before editing files you have not fully inspected, and when asked to investigate or audit (exempt lockfiles, generated files, and fixtures >1000 lines; targeted line ranges suffice for quick lookups). Do not rely on search snippets for broad changes.
- Do not lower lint or type gates, or silence warnings without an explicit reason.
- Validate unknown input once at decided trust boundaries (CLI args, wire/API payloads, schema checks, I/O) and pass typed values inward.
- Security, permission, and path checks fail closed, never open. Distinguish missing files (`ErrorKind::NotFound`) from syntax/schema errors when loading config (strip UTF-8 BOM); never silently discard permission or trust rules into empty defaults.
- Avoid defensive error swallowing around internal logic: let errors propagate (`Result`/`?`) to boundary handlers instead of returning `None`, `Default::default()`, `.ok()`, or `unwrap_or_default()` without a local recovery strategy.
- Inline single-line helpers that have only one call site unless hiding a complex boundary. Reuse existing helpers rather than adding a parallel mechanism.
- Prefer the simplest implementation that meets current requirements; avoid speculative abstractions or unsolicited refactors for hypothetical future needs.
- Never remove or downgrade code to paper over type errors from outdated dependencies; report the outdated crate and ask before bumping versions in `Cargo.toml` or `Cargo.lock`.
- Always ask before removing functionality or code that appears intentional, unless replacing superseded implementations or removing legacy compatibility paths is directly required by the requested change.
- Do not preserve backward compatibility unless the user asks for it.
- Avoid `unsafe` outside narrow OS FFI wrappers (e.g., Windows Job/ACL APIs, POSIX signals) and test env isolation; attach a `// SAFETY:` comment to every new or modified `unsafe` block.
- Never hardcode raw key checks in interactive handlers. Register defaults in `TuiAction` / `Keybindings` (`crates/mehh-tui/src/keys.rs`) so they stay configurable.
- Build outbound HTTP clients via `mehh_ai::http_safety::build_safe_http_client` (`redirect::Policy::none()`): validate every initial, redirect, and cached hop fail-closed (`normalize_and_validate_http_url` + `check_url_host_policy`) and reject any non-2xx status (`!(200..300)`).
- Guard `&str` slicing at cached byte offsets with `is_char_boundary(idx)`, and shrink any paired/derived cache synchronously whenever its backing `Vec` shrinks (`truncate`/`clear`/`drain`).
- Never split an index map and its backing slice across two independent locks; store both inside a single `Arc<Snapshot>` so readers observe one atomic snapshot.
- Keep shared runtime policy and tool handles stable across `reload()` and setters using in-place interior mutability rather than replacing `Arc`s or splitting state across locks; reapply stored CLI overrides in `reload()` without loosening a stricter active `PermissionMode` from disk, and when clearing credentials or switching sessions, evict secondary/derived caches and ephemeral tool stores (e.g., codemode `kv_store`) unconditionally.
- Pass structured block/escalation metadata across crate and module boundaries instead of substring-matching human-readable denial or error text.
- Short-circuit disabled feature gates before cloning session history or large state, and keep `try_*` UI snapshot helpers strictly non-blocking (`try_lock()`) when the underlying lock guards synchronous filesystem I/O.
- Keep sandbox/config builder invariants inside the builder via owned input structs (never overwrite builder-populated `Vec` fields such as `plan.extra_env` at call sites), and handle shell command/egress parsing across both POSIX (`\` escapes, backticks, `$(...)`) and Windows/PowerShell (`X:\...\cmd.exe`, backtick escapes, `-Param:Value`) semantics without weakening one OS to fix the other.
- Never print to stdout/stderr (`println!`/`eprintln!`) from TUI-reachable agent/tool code; return non-fatal warnings to the caller or render via `TranscriptItem::System`.

## Design, Comparison, and Planning Evidence

- For formal implementation plans, architecture designs, and codebase comparisons (not quick Q&A or small localized fixes), attach concrete, verifiable evidence to each claim and task:
  1. **Full-file & caller proof:** Read target source files in full (never extrapolate from search snippets or partial line ranges) and run `git grep` across `crates/` to cite exact `file:line` locations, struct/enum definitions, visibility (`pub` vs `pub(crate)`), and all affected callers/reset sites.
  2. **End-to-end state & OS trace:** Trace concrete multi-turn / persistence lifecycles (e.g., RAM hooks vs `SessionManager` disk persistence, `/reload`, `/new` / `/import` / `/resume` / RPC session switches) and Windows vs Unix filesystem semantics (NTFS case-preserving `rename`, `\\?\` verbatim prefixes, BOM/CRLF) before locking in an algorithm.
  3. **Existing test & UI layout check:** Grep existing unit/integration tests touching modified behavior or UI indices (e.g., row positions, tool/command counts, deduplication invariants). Report any intentional-test conflict to the user before proposing to change that test.
  4. **External repo & API proof:** When comparing against external projects (e.g., `openai/codex`) or wiring provider wire fields, verify against current upstream source files or official API docs and cite the exact file/endpoint behavior rather than relying on memory.
  5. **No hand-wavy plan steps:** Every plan task must include an `**Evidence:**` block (`file:line` + caller/test facts) and pin exact Rust types, signatures, and non-trivial algorithms (ordering, rollback, boundary validation) so no design decision is left to guesswork.
  6. **Single path & mandatory Consumers list:** When replacing a cache, reader, or formatter, remove the obsolete path in the same change rather than running two paths in parallel. When modifying persisted data formats (e.g., `Message::User`) or adding `Settings`/Tool fields, include a `**Consumers:**` inventory from `git grep` covering every reader, UI renderer, projection, env resolver, and autocomplete site.

## Code Review Focus

- Default code reviews are **functional-first** and prioritize real bugs users hit:
  1. Crashes, panics, hangs, deadlocks, and leaked child processes or background tasks.
  2. Logic and behavioral bugs in everyday user flows (CLI flags, interactive TUI keys/mouse/rendering, slash commands, provider streaming, tools, sessions/resume/reload, config/auth).
  3. Cross-platform breakage (Windows vs Linux/macOS path/process/env behavior).
  4. State corruption, dropped user data, or silently swallowed errors at boundaries.
- Do not spend review cycles on academic or contrived local security edge cases (e.g., millisecond local symlink races, NTFS alternate data streams, theoretical Bidi spoofing) unless the user explicitly asks for a security audit.
- Review end-to-end user journeys in full context, not only security patches in the recent diff.
- When an independent review subagent or workflow (e.g., `requesting-code-review`) is available, dispatch it per self-contained task (~100-200 prod LOC) rather than batching an entire multi-task phase, especially for filesystem-mutating tasks.

## Contracts, Keys, and Dead Code

- Before changing a shared function's signature, return type, or behavior, grep all callers across `crates/` and fix it in the shared place rather than patching callers piecemeal.
- Never key caches, guards, or maps on raw user- or model-supplied strings (paths, session IDs, config keys). Normalize keys first: for paths, use `mehh_tools::core::context::{canonicalize_lossy, normalize_path_for_comparison}` for policy/map keys and `mehh_tools::core::context::display_relative_path` for tool `details["files"]` and UI display (stripping `\\?\`, matching case-insensitively on Windows/macOS, and preserving filename casing); for IDs and config keys, trim, validate, and fold case where case-insensitive.
- Dead code deletion:
  - Feature / bugfix turns (surgical): only delete dead code created by your own changes or inside the immediate modified unit. Mention unrelated dead code in your report instead of expanding diff scope.
  - Before deleting any pre-existing file or cross-caller symbol (unreferenced private items created in the current turn may be removed directly), prove it is unused: (1) search a symbol that definitely exists to verify the search tool works, (2) never treat empty output as proof if the command printed errors, (3) use a real recursive tool (`git grep`, `Get-ChildItem -Recurse | Select-String`, or `rg`/`grep` when installed; PowerShell `**` is unreliable), and (4) scan the full tree (`crates/`, tests, configs, string references).
- When splitting a monolithic module (`foo.rs` -> `foo/{mod.rs, ...}`):
  - Preserve all `pub` re-exports in `mod.rs`, import non-child modules explicitly (`crate::...` rather than relying on parent `use super::*;` globs), keep doc comments attached directly to their target items, and update `FEATURE_MAP.md` ownership entries in the same change.

## Testing and Anti-Thrashing

- Prove new bugfix or feature tests fail (`RED`) before applying the fix, or verify that breaking the guard turns the test red.
- Keep test logic flat, lean, and exact: share small fixture builders inside each test module and extend cohesive scenario tests for related edge cases instead of copy-pasting verbose `SessionEntry`/`Message`/`AgentSession` setup blocks per finding. Assert on observable state with exact set/slice equality (`assert_eq!`) where duplicates matter (not loose `.any()` checks), anchor regex patterns, and verify string/slice bounds (`Option<usize>`, `is_char_boundary`, `<= len()`).
- Isolate `HOME`, `USERPROFILE`, `HOMEDRIVE`/`HOMEPATH` (cleared via `remove_var`/`env_remove`), and provider API-key env vars—behind a shared per-binary mutex (`crate::ENV_MUTEX`, `ENV_LOCK`) for in-process tests or in subprocess `Command` test helpers (`TempEnv`)—in any test that mutates or reads them, including indirect readers via `default_session_path` (`fork_at`/`clone_at_leaf`, `/fork`, `/clone`, RPC `fork`/`clone`) and `AgentSession::new`; always place temporary test `cwd` inside the fake `home` (e.g., `home.join("ws")`) or add a `.git` boundary so Windows `%TEMP%` (`C:\Users\<user>\AppData\Local\Temp`) ancestor walks (`trust_ancestors`, skills, context files) never escape into the real host profile and hang on stdin trust prompts or leak host config/skills.
- For `FauxProvider` / `MEHH_FAUX_SCRIPT` tests and E2E suites, execute at least one prompt turn and assert on observable state (emitted `--mode json` / RPC events, returned messages, session files, or disk side effects) rather than inspecting static config fields alone.
- **Real producer for cross-module tests:** Integration tests covering compaction, reload, resume, tool loops, or slash commands must derive their inputs from the real producer APIs (e.g., `SessionManager`, `AgentSession`, slash-command/autocomplete entrypoints) rather than hand-crafting synthetic `Vec<Message>` or calling private helpers.
- In headless TUI frame tests, assert `lines.len() == height`, `visible_width(&strip_ansi(line)) <= width`, and pass `show_hardware_cursor = false` to `TuiRenderer::render_frame`.
- In `tokio::select!` cancellation tests, remember non-biased `select!` may drop a losing branch before statements after `cancel.cancelled().await` run; observe cancellation via the `CancellationToken` or a `Drop` guard checking `cancel.is_cancelled()`.
- Test cross-platform branches directly via parameterized `*_for_os` helpers rather than calling a `cfg!(target_os)` wrapper first and patching simulated OS state afterward.
- Aim edits at root causes. If 2 consecutive fix attempts fail, stop and report the roadblock instead of churning files.
- Do not repeat slow build/test cycles unchanged: narrow the loop to `cargo check -p <crate>` or a single `<test_name>`, and diagnose repeated timeouts or `target/` lock contention before re-running.
- When a proposed fix fails an existing test that asserts intentional behavior, stop and report the conflict before weakening or rewriting the test.
- Never report "verified" or "done" without running the relevant checks after the final edit and citing the exact command output. For Rust changes, verify locally with targeted tests (`cargo test -p <crate> <test_name>`) and the per-crate Clippy guards in `## Commands` (use `cargo check -p <crate>` for fast intermediate iteration only). Full release builds and release binary generation (`mehh.exe`) are delegated to GitHub Actions (`.github/workflows/ci.yml`).

## Commands

- **Rust workspace (`crates/*`):**
  - **Local testing & check:** Targeted commands only: `cargo check -p <crate>`, `cargo test -p <crate> <test_name>`.
  - **Isolated crate Clippy & production guards:** Run both `cargo clippy -p <crate> --no-deps --all-targets -- -D warnings` and `cargo clippy -p <crate> --no-deps --lib --bins -- -D clippy::unwrap_used -D clippy::panic` on modified crates so local checks match CI without linting external dependencies.
  - **Workspace lints:** `[workspace.lints.clippy]` in `Cargo.toml` denies `dbg_macro`, `todo`, `unimplemented`, and `await_holding_lock` across all crates (`clippy.toml` permits test-only helpers). CI (`.github/workflows/ci.yml`) additionally enforces `-D clippy::unwrap_used -D clippy::panic` workspace-wide via `cargo clippy --locked --workspace --no-deps --lib --bins -- -D clippy::unwrap_used -D clippy::panic`.
  - **CI step safety:** In `.github/workflows/ci.yml`, put each `cargo` check in its own single-command step (never multi-line `run: |`, since `windows-latest` `pwsh` masks earlier native failures) and always pass `--no-deps` on `-D clippy::unwrap_used` / `-D clippy::panic` guards so external dependency crates are not linted with strict flags.
  - **Architecture & hygiene guardrails:** `cargo test -p mehh-cli --test workspace_guardrails` enforces the 5-layer crate dependency boundaries, `[lints] workspace = true`, UTF-8 without BOM, stale-token checks on `AGENTS.md`, `FEATURE_MAP.md` path validity, and CI production guards.
  - **Dependency & license audit:** `deny.toml` is checked in CI via `cargo-deny`.
  - **Heavy builds & release:** Do NOT run full-workspace or release builds (`cargo build --release`) locally on low-resource machines. Windows release binary builds (`mehh.exe`) and full CI checks are handled by GitHub Actions (`.github/workflows/ci.yml`).
  - **Crate dependency & feature asymmetry:** Do not assume every crate enables the same deps or Cargo features (e.g., `mehh-mcp` depends on `tracing` while `mehh-coding-agent`/`mehh-cli` do not; `tokio/test-util` is not enabled workspace-wide); verify the target crate's `Cargo.toml` before introducing macros or test-util APIs.
- **Windows PowerShell 5.1 shell:** Chain commands with `;` or `; if ($?) { ... }`, never `&&`.
  - `rg` may not be installed on Windows; use `git grep` or `Get-ChildItem -Recurse -Filter *.rs | Select-String` instead.
- Never run full workspace test suites locally unless requested by the user. Run targeted tests for modified files and iterate until they pass; use `mehh_ai::FauxProvider` for offline provider tests (no real API keys or paid tokens).
- For GitHub issue regression tests, add a comment with the issue number next to the test.
- For ad-hoc scripts, write them to a temp file in the OS temp directory (`$env:TEMP` / `/tmp`, never inside the repo), run, and remove when done; avoid multi-line scripts and `python -c` / native CLI args containing nested escaped quotes (PowerShell 5.1 strips inner quotes).
- Never commit unless the user asks.

## File Hygiene (Windows / UTF-8)

- Source files and exported text artifacts must be UTF-8 without BOM (`0xEF 0xBB 0xBF`). Never use default PowerShell `Out-File`, `Set-Content`, or `>` / `>>` redirection (PowerShell 5.1 writes UTF-16LE/UTF-8 with BOM); use `[System.IO.File]::WriteAllText(..., [System.Text.UTF8Encoding]::new($false))` or Python with `encoding="utf-8"`.
- After bulk edits, run `git diff --stat` and check for files rewritten wholesale without real content changes.
- On Windows, never issue parallel `edit_file` calls targeting the exact same file (causes file-lock errors); batch edits across distinct files and sequence multiple edits per file.

## Dependency and Install Security

- Treat `Cargo.toml` and `Cargo.lock` changes as reviewed code (`Cargo.toml` uses workspace version ranges).
- Before writing new utilities or adding a dependency, check existing workspace crates and declared deps in `Cargo.toml`; do not add new packages or bump dependency versions without explicit approval.

## Git, Issues, and PRs

Multiple agent sessions may run in this workspace simultaneously, each modifying different files. Git commands that touch files outside your changes can destroy other sessions' work.

Committing:

- Only commit files YOU changed in THIS session.
- Stage explicit paths (`git add <path1> <path2>`); never `git add -A` / `git add .`.
- Before committing, run `git status` and verify you are only staging your files (and that new files were read before staging).
- Message format: `{feat,fix,docs,refactor,chore}[(scope)]: <ASCII subject>` (optionally multiple lines; ASCII-only subject).
- Closing issues via commit: repeat `fixes #<n>` or `closes #<n>` per issue (`closes #1, closes #2`).

Never run:

- `git reset --hard`, `git checkout .`, `git checkout -- .`, `git restore .`, `git clean -fd`, `git stash`, `git add -A`, `git add .`, `git commit --no-verify`, or `git push --force`.

Rebase conflicts:

- Resolve conflicts only in files you modified; if a conflict is in another file, abort and ask the user.

Reviewing PRs and posting comments:

- Do not run `gh pr checkout`, `git switch`, or switch branches unless the user explicitly asks; inspect with `gh pr view`, `gh pr diff`, `gh api`, or `git show`.
- Write issue/PR comments to a temp file in `$env:TEMP` / `/tmp` and post with `gh issue/pr comment --body-file` (never multi-line markdown via `--body`, and remove the temp file afterward).

## Workspace Map

- Feature & verification map: see `FEATURE_MAP.md` before searching across the codebase.
- 5-layer crate hierarchy (`crates/`, allowed internal `mehh-*` deps in parentheses, enforced by `crates/mehh-cli/tests/workspace_guardrails.rs`):
  - **Layer 0 (Foundations — no internal `mehh-*` deps):** `mehh-ai`, `mehh-execpolicy`, `mehh-sandbox`, `mehh-tui`
  - **Layer 1 (Core agent loop):** `mehh-agent` (`mehh-ai`)
  - **Layer 2 (Capabilities — no cross-deps, no `mehh-tui` / `mehh-coding-agent`):** `mehh-codemode` (`mehh-agent`, `mehh-ai`), `mehh-mcp` (`mehh-agent`, `mehh-ai`, `mehh-sandbox`), `mehh-tools` (`mehh-agent`, `mehh-ai`, `mehh-sandbox`)
  - **Layer 3 (Session/TUI/RPC orchestration):** `mehh-coding-agent` (all Layer 0–2 crates)
  - **Layer 4 (CLI binary entrypoint):** `mehh-cli` (`mehh-agent`, `mehh-ai`, `mehh-coding-agent`, `mehh-tools`)

## User Override

- **Hard safety rules** (destructive Git commands, touching/staging files outside current task scope, committing/pushing without request, weakening fail-closed security/permission checks, running full-workspace/release builds locally without request, or adding/bumping dependencies in `Cargo.toml` / `Cargo.lock` without request): always ask for explicit confirmation before overriding.
- **Workflow, verification, and style defaults** (plan depth/evidence blocks, skipping test/Clippy runs when asked for static review, response length/format): follow explicit user instructions directly without asking again.
