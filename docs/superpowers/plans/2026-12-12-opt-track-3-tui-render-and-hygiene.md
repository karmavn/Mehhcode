# Mehhcode Optimization Track 3 (TUI Hot Paths, $O(\Delta)$ Streaming Render & Large-Function Decomposition) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Remove per-frame/per-keystroke allocations in `mehh-tui`, convert streaming Markdown rendering in `interactive/render.rs` from $O(N^2)$ to $O(\Delta)$, and decompose the 4 largest production functions into focused, maintainable private helpers with zero behavior regressions.

**Architecture:** Run Tracks sequentially (`Track 1 -> Track 2 -> Track 3`) so `Usage::saturating_add_assign` (Track 1 Task 5) is available for Track 3 Task 4 and shared files (`mehh-codemode/src/tool.rs`, `interactive/events/signals.rs`) never conflict. Track 3 runs bottom-up from Layer 0 (`mehh-tui`) to Layer 3 (`mehh-coding-agent`): first optimizing `ansi.rs`, `fuzzy.rs`, `markdown.rs`, and `editor.rs` (R6 — producing `truncate_to_width_with_width` & `truncate_to_width_known`), then making `interactive/render.rs` streaming Markdown incremental $O(\Delta)$ and eliminating per-frame `compact_path`/scrollbar double-width work (R4), then decomposing `render_interactive_frame`, `render_markdown`, `handle_editor_key_inner`, and `run_child_prompt` into pure/focused private helpers (Q4).

**Tech Stack:** Rust 2021 workspace (`mehh-tui`, `mehh-coding-agent`), `pulldown-cmark`, `unicode-segmentation`, `unicode-width`, Windows PowerShell 5.1.

**Spec:** User Optimization Priority Matrix (R6 [P2], R4 [P1], Q4 [P3]) + `AGENTS.md` + `crates/mehh-cli/tests/{workspace_guardrails,anti_drift_guardrails,wiring_contracts}.rs`.

## Global Constraints

- Rust Edition 2021; Windows PowerShell 5.1 (`;` chaining, never `&&`; write UTF-8 without BOM).
- Zero `.unwrap()`, `panic!()`, `dbg!()`, `todo!()`, `unimplemented!()`, `await_holding_lock`, or `#[allow(clippy::unwrap_used|clippy::panic|warnings)]` in production code.
- **CRITICAL**: Zero raw supplementary emoji characters (`U+1F300..=U+1FAFF`) anywhere in `.rs` files — `workspace_guardrails.rs:1624` scans raw file contents including `#[cfg(test)]` blocks inside non-`tests.rs` files (`ansi.rs`, `fuzzy.rs`, `markdown.rs`, `editor.rs`). Always use `\u{...}` escapes in test strings!
- Layer 0 (`mehh-tui`) MUST remain free of `mehh-*` dependencies.
- Never use `OnceLock` for `user_home_dir()` / `compact_path` because tests mutate `HOME`/`USERPROFILE` via `HomeEnvGuard`; cache per `InteractiveState` keyed on `(cwd, width)` instead.
- Do not change public signatures of `render_interactive_frame`, `render_markdown`, `Editor::render_with_options`, or `run_child_prompt`.
- Run targeted checks only (`cargo clippy --no-deps -p <crate> --lib --bins -- -D clippy::unwrap_used -D clippy::panic`, `cargo test -p <crate> --lib|--test <file>`); never run `cargo build --release` or full-workspace test suites locally.
- Run an independent `/requesting-code-review` gate after each task before proceeding to the next.

## Review Focus

- `ansi::visible_width` chunked fallback on emoji/ZWJ/combining marks wrapped in SGR and OSC8 ANSI escapes (written with `\u{...}` escapes) must match `visible_width(&strip_ansi(s))` exactly (pinned in Task 1).
- `fuzzy::damerau_levenshtein_ci` on non-ASCII Unicode (Vietnamese diacritics, CJK) and adjacent transpositions must match full-matrix Damerau-Levenshtein identically (pinned in Task 1).
- `editor::visual_wrap_chunks` on NFD Vietnamese combining marks and wide CJK characters must return identical char-index boundaries with zero per-token `String` allocations (pinned in Task 1).
- `render_markdown_incremental_parts` append-only fast path must fall back to full render when a reference-link definition (`[id]: https://...`) appears in the streaming tail after `cached.prefix_byte_len`, matching `mehh_tui::render_markdown` byte-for-byte (pinned in Task 2).
- `render_markdown_incremental_parts` when text is replaced, shortened, or has a stale non-char-boundary `prefix_byte_len` must never panic and must render identically to `mehh_tui::render_markdown` (pinned in Task 2).

---

### Task 1 (R6 — P2): Optimize `mehh-tui` Hot Paths (`ansi.rs`, `fuzzy.rs`, `markdown.rs`, `editor.rs`)

**Files:**
- Modify: `crates/mehh-tui/src/ansi.rs:266-345,673-854`
- Modify: `crates/mehh-tui/src/tui.rs:365-366`
- Modify: `crates/mehh-tui/src/components/markdown.rs:102-307,321-405,713-720`
- Modify: `crates/mehh-tui/src/components/editor.rs:749-781,1828-1921`
- Modify: `crates/mehh-tui/src/fuzzy.rs:530-605`

**Evidence:**
- `ansi.rs:266-345`: `visible_width` fallback allocates `strip_ansi(s)` when encountering non-BMP/emoji/combining chars instead of scanning plain slices between `next_ansi_pos` escapes.
- `ansi.rs:673-854`, `tui.rs:365-366`, `markdown.rs:242-243,713-720`: callers call `visible_width` before and/or immediately after `truncate_to_width`, double-scanning every cell/line.
- `markdown.rs:275-307`: `BlockquotePrefixCache` caches only one `depth`, forcing rebuilds and `to_string()` clones on nested blockquotes.
- `editor.rs:749-781`: `matching_history_entry` allocates `entry.to_ascii_lowercase()` for up to 500 history entries + a `Vec<&str>` on every Ctrl+R frame.
- `editor.rs:1828-1921`: `visual_wrap_chunks` allocates a `String` per word/whitespace token just to call `visible_width(&s)`.
- `fuzzy.rs:530-605`: `damerau_levenshtein_ci` allocates `(n+1)` `Vec` rows per candidate and has **0** dedicated unit tests in `fuzzy.rs`.

**Consumers:**
- `truncate_to_width_with_width`: exported from `mehh-tui` (`pub fn` in `ansi.rs`, re-exported in `mehh-tui/src/lib.rs`) for `markdown.rs`.
- `truncate_to_width_known`: exported from `mehh-tui` (`pub fn` in `ansi.rs`, re-exported in `mehh-tui/src/lib.rs`) for `tui.rs` and Task 2 (`interactive/render.rs` scrollbar).

**Interfaces:**
- Consumes: None.
- Produces:
  - `pub fn truncate_to_width_with_width(s: &str, max_width: usize, ellipsis: &str, pad: bool) -> (String, usize)` in `crates/mehh-tui/src/ansi.rs` (re-exported from `crates/mehh-tui/src/lib.rs`).
  - `pub fn truncate_to_width_known(s: &str, s_width: usize, max_width: usize, ellipsis: &str, pad: bool) -> String` in `crates/mehh-tui/src/ansi.rs` (re-exported from `crates/mehh-tui/src/lib.rs`, backed by shared `truncate_to_width_inner`).

- [ ] **Step 1: Write failing unit tests across `ansi.rs`, `fuzzy.rs`, `markdown.rs`, `editor.rs`**

1. In `crates/mehh-tui/src/ansi.rs`:
   - `truncate_to_width_with_width_matches_visible_width_for_ascii_cjk_and_ansi`: test ASCII, CJK, ANSI SGR, `pad = true/false`, and verify `(out, w)` always satisfies `w == visible_width(&out)` and `truncate_to_width_known(s, visible_width(s), ...)` matches `truncate_to_width(s, ...)`.
   - `visible_width_fallback_handles_styled_emoji_zwj_and_combining_without_strip_drift`: construct strings using `\u{1F600}`, `\u{1F468}\u{200D}\u{1F4BB}`, NFD `e\u{0301}` wrapped in SGR + OSC8 escapes, **and mid-cluster ANSI splits** (`"\u{2764}\x1b[31m\u{FE0F}\x1b[0m"` -> width 2, `"\u{1F468}\x1b[31m\u{200D}\u{1F4BB}\x1b[0m"` -> width 2, `"\u{1F44D}\x1b[31m\u{1F3FD}\x1b[0m"` -> width 2); assert `visible_width(s) == visible_width(&strip_ansi(s))`.
2. In `crates/mehh-tui/src/fuzzy.rs`:
   - `damerau_levenshtein_ci_handles_ascii_transpositions_and_unicode`: test exact match, case-insensitive ASCII, adjacent transposition (`"ab"` vs `"ba"` == 1), insertions/deletions, empty strings, and Vietnamese/CJK Unicode (`"ti\u{1ebf}ng"` vs `"tieng"`).
   - `suggest_closest_picks_best_candidate_within_threshold`.
3. In `crates/mehh-tui/src/components/editor.rs`:
   - `matching_history_entry_case_insensitive_offset_and_unicode`: test empty query, ASCII case-insensitive match, cyclic `match_offset`, and non-ASCII fallback.
4. In `crates/mehh-tui/src/components/markdown.rs`:
   - `blockquote_prefix_cache_slices_nested_depths_identically`: verify depth 0, 1, 3, 2, 1 produce exact expected ANSI prefixes (including `' '` after `reset`).

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p mehh-tui --lib truncate_to_width_with_width`
Expected: FAIL (`not found`).

- [ ] **Step 3: Implement R6 optimizations**

1. `ansi.rs`:
   - Extract `truncate_to_width_inner(s: &str, s_width: usize, max_width: usize, ellipsis: &str, pad: bool) -> (String, usize)` and export both `pub fn truncate_to_width_with_width(...) -> (String, usize)` and `pub fn truncate_to_width_known(s: &str, s_width: usize, max_width: usize, ellipsis: &str, pad: bool) -> String` (re-export both in `mehh-tui/src/lib.rs`), delegating `truncate_to_width` to `truncate_to_width_with_width(...).0`.
   - In `visible_width` fallback, iterate plain non-ANSI segments between `next_ansi_pos` jumps; if a non-empty chunk precedes an ANSI escape AND the next non-empty chunk starts with a non-ASCII byte (`next_chunk.as_bytes()[0] >= 0x80`), fall back to `strip_ansi(s)` so mid-cluster ANSI splits match `visible_width(&strip_ansi(s))` 100%; otherwise sum `grapheme_width` directly with zero allocations.
2. `markdown.rs:242-243,713-720` -> use `truncate_to_width_with_width`; `tui.rs:365-366` -> use `truncate_to_width_known(line, line_w, width, "", false)` (preserving the overflow check and zero-clone fast path for non-overflowing lines).
3. `markdown.rs:275-307`: grow a single `prefix: String` in `BlockquotePrefixCache` up to max depth seen pushing `quote_color`, `'│'`, `reset`, `' '` in exact order (space AFTER `reset`), and expose `fn get_pair(&mut self, d1: usize, d2: usize) -> (&str, &str)` (or `ensure_depth` + `slice`) to avoid Rust `E0499` double `&mut self` borrows in `push_blockquote_line_with_list` and `push_blockquote_lines_with_list`.
4. `editor.rs`:
   - `visual_wrap_chunks` (`L1828-1921`): iterate `line.char_indices()` storing `(start_char, end_char, start_byte, end_byte, vis_w, is_space)` in `tokens` and measuring `visible_width(&line[start_byte..end_byte])` — eliminating per-token `String` allocations, upfront `line.chars().count()`, and the two $O(N)$ `char_to_byte_idx` scans (`L1878-1879`).
   - `matching_history_entry` (`L749-781`): handle `trimmed.is_empty()` in $O(1)$ (`self.history.len() - 1 - (match_offset % self.history.len())`), use zero-alloc ASCII case-insensitive substring check (`haystack.as_bytes().windows(q.len()).any(|w| w.eq_ignore_ascii_case(q.as_bytes()))`), and capture `if count == match_offset` in pass 1 so pass 2 runs only when `match_offset >= count`.
5. `fuzzy.rs:530-605`: rewrite `damerau_levenshtein_ci` with 3 flat rolling buffers (`prev2`, `prev1`, `curr` of length `m + 1`) and a `&[u8]` fast path when `a.is_ascii() && b.is_ascii()`.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-tui --lib; cargo test -p mehh-cli --test workspace_guardrails crate_sources_have_no_supplementary_emojis; cargo clippy --no-deps -p mehh-tui --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(mehh-tui): remove hot-path allocations in ansi, fuzzy, markdown, and editor`, then run `/requesting-code-review`.

---

### Task 2 (R4 — P1): $O(\Delta)$ Streaming Markdown Render & Frame Caching in `interactive/render.rs`

**Files:**
- Modify: `crates/mehh-coding-agent/src/interactive/state.rs:121-150,320-444`
- Modify: `crates/mehh-coding-agent/src/interactive/render.rs:161-232,620-684,956-1215,1375-1390,2180-2305,2547-2583`
- Modify: `crates/mehh-coding-agent/src/interactive/events/signals.rs:159-161`

**Evidence:**
- `interactive/render.rs:956-1190`: on every 80ms tick during streaming, `render_interactive_frame` hashes the entire text (`hash_str_128`), `find_safe_markdown_split_with_html` rescans from byte 0, and `render_markdown_incremental_parts` re-hashes `[..split_byte]` from byte 0 ($O(N^2 / \text{chunk})$).
- `interactive/render.rs:1380`: calls `compact_path(&session.cwd, 14)` -> `path_is_under_home` -> `crate::user_home_dir()` on every frame.
- `interactive/render.rs:2558-2576`: scrollbar loop calls `visible_width(line)` and then `truncate_to_width(line, ...)` (which recomputes `visible_width(line)` again).
- Existing tests (`interactive/tests.rs:6700,6771,6795` incremental markdown; `:1355,1363,9075,10047` `compact_path`; `:1593,10328` frame regressions) pin byte-for-byte parity with `mehh_tui::render_markdown` and `compact_path`.

**Consumers:**
- `StreamingMarkdownPrefix` (`interactive/state.rs:121-129`, internal `pub(super)`).
- `InteractiveState` (`interactive/state.rs:320-444`).

**Interfaces:**
- Consumes: `mehh_tui::truncate_to_width_known` (Task 1).
- Produces:
  - `cached_compact_cwd: Mutex<Option<(PathBuf, usize, String)>>` (stores already-sanitized compact path) and `streaming_append_only: Option<(usize, u64)>` on `InteractiveState`
  - `IncrementalHasher128` (true byte-streaming hasher in `interactive/render.rs`)
  - `find_safe_markdown_split_from(src: &str, start_byte: usize) -> SplitScanResult` (internal to `interactive/render.rs`; always returns **absolute byte offsets into `src`**, with `split_byte > start_byte`)

- [ ] **Step 1: Write failing unit tests in `crates/mehh-coding-agent/src/interactive/tests.rs`**

1. `incremental_streaming_markdown_falls_back_when_ref_link_arrives_in_tail`:
   - Stream a > 512 B document with `[link][r1]` in paragraph 1 (committed into `cached.prefix_lines`), then append `\n\n[r1]: https://example.com\n` in the final chunk; assert output matches `mehh_tui::render_markdown(full, &theme, width)` byte-for-byte.
2. `incremental_streaming_markdown_handles_shortened_or_mutated_prefix_safely`:
   - Stream 600 B, then pass a shorter or mutated 400 B string reusing previous `StreamingMarkdownPrefix`; assert no panic and exact match with `mehh_tui::render_markdown`.
3. `incremental_streaming_markdown_advances_boundary_across_code_fence_and_html_block`:
   - Stream chunk-by-chunk across a fenced code block, an HTML block, and trailing paragraphs; assert every intermediate step matches `mehh_tui::render_markdown(partial, &theme, width)` byte-for-byte.

- [ ] **Step 2: Run tests to verify baseline / new assertions**

Run: `cargo test -p mehh-coding-agent --lib incremental_streaming_markdown`
Expected: Confirm test harness compiles and baseline tests pass (or fail on new signature).

- [ ] **Step 3: Implement R4 optimizations in `interactive/state.rs` and `interactive/render.rs`**

1. Replace `FastHasher128`'s non-streaming `prefix_hash` in `StreamingMarkdownPrefix` (`state.rs:121-129`) with a true byte-streaming `IncrementalHasher128` (`h1`, `h2`, `rem: [u8; 8]`, `rem_len: u8`, mixing `total_len` only in `finish()`) so advancing `old_split -> new_split` feeds `&clean_text[old_split..new_split]` in $O(|\text{mid}|)$ while keeping the full prefix hash exact.
2. Track strict append-only provenance in `InteractiveState` (`streaming_append_only: Option<(usize, u64)>`) set ONLY in `interactive/events/signals.rs:159-161` on `TextDelta` `text.push_str(delta)` and cleared on any replace/clear/pop/truncate. Pass `trusted_append_only: bool` into `render_markdown_incremental_parts` (keep existing 5-arg `render_markdown_incremental` test wrapper defaulting to `false`, and add a streaming test helper passing `true`).
3. In `render.rs`:
   - Implement `find_safe_markdown_split_from(src: &str, start_byte: usize) -> SplitScanResult` returning `Clean(Option<(usize, bool)>)` or `SawRefLinkDef` where the returned `split_byte` is an **absolute byte offset into `src`** (`split_byte > start_byte`, never relative to `tail`, preventing double-adding `start_byte`). ONLY apply the `src.len() < 256` early return when `start_byte == 0`; when `start_byte > 0`, ALWAYS scan `&src[start_byte..]` for `SawRefLinkDef` and new splits regardless of tail length!
   - Fast append-only path in `render_markdown_incremental_parts`: enter ONLY when `trusted_append_only && matches!(clean_text, Cow::Borrowed(_))` (protecting against both early-prefix edits and retroactively stripped unclosed OSC/APC/DCS escapes), `prev` matches `(width, theme_name_hash, theme_generation)`, `clean_text.len() >= cached.prefix_byte_len`, `clean_text.is_char_boundary(cached.prefix_byte_len)`, and `!clean_text[cached.prefix_byte_len..].trim().is_empty()` (`render.rs:1126-1133`):
     - Call `find_safe_markdown_split_from(clean_text, cached.prefix_byte_len)`.
     - If `SawRefLinkDef` -> fall back to full `mehh_tui::render_markdown(clean_text, theme, width)` and return `next_cache = None` (`tests.rs:6766`).
     - If `Clean(None)` (no new split after `cached.prefix_byte_len`) -> directly reuse `Arc::clone(&cached.prefix_lines)` and render only `tail = clean_text[cached.prefix_byte_len..].trim_start_matches(['\r', '\n'])` ($O(|\text{tail}|)$!).
     - If `Clean(Some((split_byte, new_ends_with_html_block)))` -> slice with absolute `split_byte`: `mid = clean_text[cached.prefix_byte_len..split_byte].trim_start_matches(['\r', '\n'])` and `new_tail = clean_text[split_byte..].trim_start_matches(['\r', '\n'])` (preserving trailing newlines in `new_tail`, matching `render.rs:1125,1150`), pass OLD `cached.ends_with_html_block` into `md_blocks_need_blank_sep`, append to prefix lines, advance `IncrementalHasher128` over `&clean_text[cached.prefix_byte_len..split_byte]`, and store `new_ends_with_html_block` in `next_cache`.
4. In `render_interactive_frame` (`L2180-2301`, `CachedTranscriptEntry.text_hash: Option<[u8; 16]>`):
   - Only skip `hash_str_128(text)` when `is_current_item && item_rev.is_some() && cache[item_idx].as_ref().is_none_or(|e| e.item_rev != item_rev)`.
   - NEVER compare `Option<[u8; 16]>` with `==` (avoids `None == None` freezing live streaming!); compare hashes strictly with `matches!((a, b), (Some(x), Some(y)) if x == y)`, and also allow `reuse_text` when `prev.item_rev.is_some() && prev.item_rev == item_rev` (so toggling `thinking_expanded` mid-stream does not re-render text).
5. Add `cached_compact_cwd: Mutex<Option<(PathBuf, usize, String)>>` on `InteractiveState` and store the already-sanitized `sanitize_terminal_text(&compact_path(&session.cwd, 14), false)` via `mehh_ai::lock_recover` at `render.rs:1380` (invalidates automatically if `cwd` or `max_len` changes; never uses `OnceLock`).
6. In the scrollbar loop (`render.rs:2547-2583`): use `mehh_tui::truncate_to_width_known(line, line_w, transcript_width, "...", true)` when truncating so `visible_width` is never computed twice while keeping `theme.reset()` logic intact.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-coding-agent --lib incremental_streaming_markdown; cargo test -p mehh-coding-agent --lib compact_path; cargo test -p mehh-coding-agent --lib render_interactive_frame; cargo test -p mehh-coding-agent --lib phase3_render_and_markdown_regressions; cargo clippy --no-deps -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `perf(tui-render): make streaming markdown incremental O(delta) and cache compact cwd`, then run `/requesting-code-review`.

---

### Task 3 (Q4-TUI — P3): Decompose `render_interactive_frame`, `render_markdown` & `handle_editor_key_inner`

**Files:**
- Modify: `crates/mehh-coding-agent/src/interactive/render.rs:1218-2690`
- Modify: `crates/mehh-tui/src/components/markdown.rs:460-1259`
- Modify: `crates/mehh-tui/src/components/editor.rs:1244-1766`

**Evidence:**
- `render_interactive_frame` is 1,473 lines (`render.rs:1218-2690`) with 6 distinct sections.
- `render_markdown` is 800 lines (`markdown.rs:460-1259`).
- `handle_editor_key_inner` is 523 lines (`editor.rs:1244-1766`).
- Verified in `anti_drift_guardrails.rs`: NONE of these 3 functions are parsed by body-inspection guardrails; private helper extraction is 100% guardrail-safe.

**Consumers:**
- None (public signatures and rendered outputs remain byte-for-byte identical).

**Interfaces:**
- Consumes: Task 1 & Task 2 optimizations intact.
- Produces: Private helpers only:
  - In `interactive/render.rs`: `render_header`, `render_footer`, `render_bottom_modal_or_dock`, `render_transcript_segments`, `compose_frame_with_regions`
  - In `markdown.rs`: `struct MarkdownRenderState<'a>` with private handlers `handle_code_block_event`, `handle_table_event`, `handle_link_or_image_event`, `handle_list_event`
  - In `editor.rs`: `handle_history_search_key`, `handle_autocomplete_key`, `handle_cursor_navigation_key`, `handle_edit_and_kill_ring_key`

- [ ] **Step 1: Verify existing determinism/regression tests pass before refactor**

Run: `cargo test -p mehh-tui --lib; cargo test -p mehh-coding-agent --lib render_interactive_frame`
Expected: PASS.

- [ ] **Step 2: Split `render_interactive_frame` in `interactive/render.rs`**

Extract the 5 focused private helpers (`render_header`, `render_footer`, `render_bottom_modal_or_dock`, `render_transcript_segments`, `compose_frame_with_regions`) preserving exact layout, click regions, scroll anchor, and cache logic.

- [ ] **Step 3: Split `render_markdown` in `markdown.rs` and `handle_editor_key_inner` in `editor.rs`**

1. In `markdown.rs`: bundle loop state into private `struct MarkdownRenderState<'a>` and move code-block, table, link/image, and list event arms into dedicated private methods.
2. In `editor.rs`: move Ctrl+R history search, autocomplete (`handle_autocomplete_key(&mut self, key: &str, mask: u32) -> Option<(EditorKeyResult, Option<String>)>` returning `None` on `already_exact` after `self.clear_autocomplete()` so `handle_editor_key_inner` falls through to `Submit` at `L1374`), cursor navigation, and editing/kill-ring arms into dedicated private methods on `Editor`.

- [ ] **Step 4: Verify**

Run: `cargo test -p mehh-tui --lib; cargo test -p mehh-coding-agent --lib interactive::tests; cargo test -p mehh-cli --test anti_drift_guardrails; cargo test -p mehh-cli --test workspace_guardrails; cargo clippy --no-deps -p mehh-tui -p mehh-coding-agent --lib -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit & review gate**

Commit with `refactor(tui): decompose render_interactive_frame, render_markdown, and handle_editor_key_inner`, then run `/requesting-code-review`.

---

### Task 4 (Q4-Subagent — P3): Decompose `run_child_prompt` & Final Guardrail Verification

**Files:**
- Modify: `crates/mehh-coding-agent/src/subagent/runner.rs:496-1211`

**Evidence:**
- `run_child_prompt` (`subagent/runner.rs:496-1211`) is 716 lines spanning tool filtering, event forwarding, hook wiring, attempt/rescue loop, and force-finalization.
- Verified in `anti_drift_guardrails.rs`: `run_child_prompt` is not parsed by body-inspection guardrails; `SubagentTool::new(` and `clone_for_child` are in `agent_session/tools.rs` and `subagent/mod.rs` (untouched here).

**Consumers:**
- `subagent/mod.rs:749,937`, `subagent/tests.rs:847,864` (signature unchanged).

**Interfaces:**
- Consumes: `Usage::saturating_add_assign` (Track 1 Task 5, if already merged; otherwise existing usage accumulation).
- Produces: Private helpers in `subagent/runner.rs`: `build_child_loop_config`, `wire_child_hooks`, `run_child_attempt_loop`, `force_finalize_child_response`.

- [ ] **Step 1: Verify existing subagent tests pass before refactor**

Run: `cargo test -p mehh-coding-agent --lib subagent; cargo test -p mehh-coding-agent --test test_subagent_control; cargo test -p mehh-coding-agent --test test_subagent_lifecycle; cargo test -p mehh-coding-agent --test test_subagent_cancel; cargo test -p mehh-coding-agent --test test_subagent_lead_worker`
Expected: PASS.

- [ ] **Step 2: Split `run_child_prompt` into private helpers in `crates/mehh-coding-agent/src/subagent/runner.rs`**

Extract `build_child_loop_config`, `wire_child_hooks`, `run_child_attempt_loop`, and `force_finalize_child_response` with zero behavior change and zero `.unwrap()`/`.expect()`/`panic!()`, preserving three critical invariants:
1. `_cancel_guard = child_cancel.clone().drop_guard()` (`L783`) stays in `run_child_prompt` across BOTH `run_child_attempt_loop` and `force_finalize_child_response`.
2. `usage: &mut Usage` and `manifest: &mut SubagentManifest` are passed mutably so partial token/cost usage on `Aborted`/`TimedOut`/`ModelError` stays intact in `ChildRunFailure`.
3. Existing block-scoped `MutexGuard` drops before `.await` (`L840-871,972-987,1095-1098`) remain intact (`Send` + `clippy::await_holding_lock`).

- [ ] **Step 3: Verify & run final post-all-tracks guardrail and workspace clippy gate**

Run: `cargo test -p mehh-coding-agent --lib subagent; cargo test -p mehh-coding-agent --test test_subagent_control; cargo test -p mehh-coding-agent --test test_subagent_lifecycle; cargo test -p mehh-coding-agent --test test_subagent_cancel; cargo test -p mehh-coding-agent --test test_subagent_lead_worker; cargo test -p mehh-cli --test workspace_guardrails; cargo test -p mehh-cli --test anti_drift_guardrails; cargo test -p mehh-cli --test wiring_contracts; cargo clippy --locked --workspace --no-deps --lib --bins -- -D warnings -D clippy::unwrap_used -D clippy::panic`
Expected: PASS, 0 warnings.

- [ ] **Step 4: Commit & review gate**

Commit with `refactor(subagent): decompose run_child_prompt into focused private helpers`, then run `/requesting-code-review`.
