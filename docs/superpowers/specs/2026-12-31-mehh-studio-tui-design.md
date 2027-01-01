# Mehh Studio TUI Design (`2026-12-31`)

## Intent & Why

Nâng cấp toàn diện TUI của Mehhcode theo hướng **B · Mehh Studio** (người dùng đã chọn sau khi xem bản demo tương tác `mehhcode-tui-demo.html`):
- Giữ độ thoáng, sạch, dễ đọc và **copy không dính viền** kiểu **Claude Code** cho transcript, code block và diff.
- Bổ sung thanh **Live Activity Side Rail** bên phải kiểu **Hermes** khi terminal đủ rộng (`>= 120` cột), tự gọn xuống header chip khi `< 120` cột.
- Giữ trọn bản sắc **MehhCat**, engine `mehh-tui` không thêm dependency ngoài, xử lý tiếng Việt IME/grapheme, `NO_COLOR`/`Ansi16`, bảo mật ANSI/OSC-8, và toàn bộ contract duyệt lệnh.

---

## Verified Codebase Evidence

- **`crates/mehh-tui/src/theme.rs:488-596, 700-735, 920-942, 984-1007`:**
  - 8 preset có sẵn: `dark`, `light`, `catppuccin-mocha`, `tokyo-night`, `dracula`, `nord`, `gruvbox`, `oled-black`.
  - Đã có sẵn `diff_add_bg`, `diff_del_bg`, `surface_elevated`, `user_bg`, `selected_bg`, `md_code`, `md_heading`, `md_link`, `md_quote`.
  - `ColorProfile` (`None`, `Ansi16`, `Ansi256`, `TrueColor`) hạ cấp qua `Theme::with_color_profile` (`theme.rs:700-735`), JSON override đi qua `apply_color!` (`theme.rs:920-942`).
  - Test `theme.rs:984-985, 998-1007` khóa cứng giá trị chính xác của `Theme::dark().surface_elevated` (`\x1b[48;2;30;32;40m`) và `Theme::light().surface_elevated` (`\x1b[48;2;244;244;245m`), cùng fallback khi custom JSON thiếu `surface_elevated`.
- **`crates/mehh-tui/src/components/markdown.rs:607-720, 1243-1245, 1608-1610`:**
  - Fenced code block hiện vẽ khung 4 cạnh `┌─ lang ──┐ ... │ ... │ ... └────┘` với màu phẳng `self.code_color`.
  - Test bảng Markdown (`markdown.rs:1243-1245`) assert `┌ ┬ ┐` / `└ ┴ ┘`.
  - **Test khóa code block 4 cạnh:** `markdown_table_header_only_alignment_hardbreak_image_and_deep_blockquote` case #10 (`markdown.rs:1608-1610`) assert `assert!(qlc_plain.iter().any(|l| l.starts_with("│ - ┌")), "{qlc_plain:?}");` — **bắt buộc phải cập nhật** khi bỏ khung 4 cạnh.
- **`crates/mehh-tui/src/keys.rs:231-410`:**
  - `ALL_TUI_ACTIONS` hiện có **32** variant (`const _: () = assert!((TuiAction::ToggleToolOutput as u32) < 64)` tại `keys.rs:273`).
  - Các tổ hợp `alt+b`, `alt+f`, `alt+d`, `alt+y`, `alt+p`, `alt+n`, `alt+m`, `alt+j`, `alt+o`, `alt+enter`, `alt+left`, `alt+right`, `alt+backspace`, `alt+delete` đã dùng; **`alt+l` hiện chưa gán**.
- **`crates/mehh-interactive/src/events/mod.rs:981, 1618-1664` & `commands/mod.rs:48-87, 634-662`:**
  - Production `Editor` đã đặt `.with_prefix(" ❯ ")` tại `events/mod.rs:981`.
  - Mọi global toggle hotkey (`ToggleToolOutput`, `ToggleThinking`, `OpenJobs`, `CycleModel`) được xử lý tại **`events/mod.rs:1618-1664`** (không phải `events/input.rs`).
  - `BUILTIN_SLASH_COMMANDS` (`commands/mod.rs:48-87`) được đối chiếu 1-1 với mọi arm trong `handle_slash_command` và `/help`; `format_hotkeys` (`commands/mod.rs:634-662`) khai báo bảng phím tắt thủ công.
- **`crates/mehh-interactive/src/render.rs:512-545, 566-852, 1030-1275, 1343-1380`:**
  - `render_user_turn` dùng `theme.user_prefix` và `theme.user_bg` (được khóa `visible_width == 20` và `Theme::dark().user_bg == "\x1b[48;2;35;38;46m"` tại `tests/render.rs:186-200`).
  - `status_icon` dùng `⠋`, `✓`, `✗`, `◌` (được assert ở `tests/render.rs:202-208`).
  - `render_header` bật màn hình chào MehhCat khi `width >= 52 && height >= 17` (và onboarding login khi `height >= 23`); hiển thị `cwd_compact` (`state.cached_compact_cwd`, `state.rs:642`, khóa tại `tests/events.rs:4538-4569`) và row 1 (`git`/`edits`/`turn avg tok/s`, dùng `state.turn_output_start`, `state.rs:521`, khóa tại `tests/ui_waves.rs:143-155`).
  - `render_footer` dùng ngưỡng cứng (`width >= f_left.col + ...`), dễ phải cắt giữa cụm metric trên màn hình hẹp.
  - `render_interactive_frame` tính `layout_sig`, scrollbar 1 cột, bottom-anchor cho dock/footer, ánh xạ `ClickRegion` theo display cell, và có test nội bộ `decomposed_frame_helpers_compose_identically_to_render_interactive_frame` (`render.rs:1343-1380`).
- **`crates/mehh-interactive/src/render/transcript.rs:33-122, 292-495`:**
  - `emphasize_change` tô đậm (`bold_open`/`bold_close`) phần khác nhau giữa cặp dòng `-`/`+`, chưa có màu nền nhấn mạnh nội dòng (`diff_add_hi_bg`/`diff_del_hi_bg`).
  - `render_tool_call_diff_lines` đã dùng `diff_add_bg`/`diff_del_bg`, chỉ có 1 cột số dòng khi `transcript_width >= 45`.
  - `ToolCall` dùng nhánh `├─ ` / `└─ `, thu gọn output > 2 dòng khi `!tools_expanded` với gợi ý `Alt+O`.
- **`crates/mehh-interactive/src/render/dock.rs:65-178, 534-657`:**
  - `ToolApproval` giữ contract 12 dòng: `choices_floor = len.clamp(1, 3) + 2`, khi `inner_preview_max == 2 && pending.preview.is_some()` hiển thị dòng preview lệnh trên row 2, và giữ `Allow once` + `Deny` trong box selector.
  - `render_prompt_dock` hiện bọc `Editor` trong `BorderedBox` `BorderStyle::Rounded` với tiêu đề dài và hiển thị `Ln`/`lines`/`Col` khi `editor.lines.len() > 1`.
- **`crates/mehh-interactive/src/render/mehhcat.rs:1-166`:**
  - Logo pixel `13×6`, không có idle poll loop (`next_delay`: `[3200, 160, 3200, 240, 5200, 160, 9000]` ms rồi dừng ngủ).
  - `face()` trả về `=>.<=`, `=o.o=`, `=x.x=`, `=^.^=`, `=•.•=`.
- **Dữ liệu sẵn có (không cần thêm API ở `mehh-coding-agent` / `mehh-tools`):**
  - `InteractiveState` có `branch_label`, `turn_edits`, `total_input_tokens`, `total_output_tokens`, `total_cache_read_tokens`, `total_cost`, `items` (`TranscriptItem::ToolCall { diff, args_summary, .. }`).
  - `AgentSession` có `subagent_control().list()` (`subagent_control.rs:106`), `shell_jobs().active()` (`ActiveShell` ở `shell_jobs.rs:38`), `workflow()`, `cost_snapshot()`, `try_sandbox_config()`.
- **Guardrails & test contracts bắt buộc giữ nguyên / cập nhật có chủ đích:**
  - `crates/mehh-cli/tests/workspace_guardrails.rs`: không dùng supplementary emoji (`>= U+10000`) trong `crates/`, không thêm production `unsafe` ngoài `mehh-sandbox`, không `println!`/`eprintln!` trong crate TUI, không blocking FS/git trong hot render path (`async_ui_hot_paths_do_not_call_blocking_apis_outside_spawn_blocking`).
  - `crates/mehh-cli/tests/anti_drift_guardrails.rs:2324-2396`: `interactive_slash_commands_and_settings_keys_stay_in_lockstep` ép khớp 1-1 `BUILTIN_SLASH_COMMANDS` với mọi arm trong `handle_slash_command`; `tests/events.rs:1487-1493` ép `/help` chứa mọi `cmd.id`.
  - `crates/mehh-cli/tests/wiring_contracts.rs:1007-1015`: `ui_hotkeys_advertised_in_help_have_handlers_in_events` yêu cầu mọi phím tắt quảng cáo trong `/help` phải có handler thật (cần thêm `TuiAction::ToggleSideRail`).
  - `crates/mehh-interactive/src/tests/commands.rs:91-177`: kiểm tra dùng đúng token theme (`accent`, `user_prefix`, `text`, `dim`, `thinking_text`, `tool_success`, `md_heading`) và không còn ANSI cứng cũ (`\x1b[1;36m`, `\x1b[1;32m`, `\x1b[2;3m`).
  - `crates/mehh-interactive/src/tests/commands.rs:360-366`: assert `[sb:ro+net]` tồn tại ở `120×30` khi `state.items` không rỗng (`rail_visible == true`).
  - `crates/mehh-interactive/src/tests/events.rs:174-192`: assert `cost unknown` / `$0.0000` trên dòng footer `frame[23]` ở `120×24` (`rail_visible == true`) — cần cập nhật có chủ đích khi cost chuyển sang rail ở `>= 120` cột.
  - `crates/mehh-interactive/src/tests/render.rs:186-200`: khóa `visible_width == 20` cho `render_user_turn` và `Theme::dark().user_bg == "\x1b[48;2;35;38;46m"`.
  - `crates/mehh-interactive/src/tests/ui_waves.rs:120-259`: kiểm tra `├─`, `└─`, `+1`, `−1`, `43`, `Thinking`, `git main`, `64.0 tok/s`, `2 lines`, `ctx `, `Shell command`, `Alt+O`, và `ClickAction::ApproveToolChoice`.
  - `crates/mehh-interactive/src/tests/mehhcat.rs:68-90, 190, 239`: khóa breakpoint `52×17`, `before.ends_with("    ")`, `after_end.starts_with("...")` (ASCII 3 chấm), onboarding `height >= 23`, `NO_COLOR`, và `╭`/`╰` không-modal trên prompt dock (`:239`, cập nhật có chủ đích).

---

## Goals, Non-Goals, Anti-Goals

### Goals
1. **Code block copy-safe + syntax highlight nhẹ (zero-dep):** Thay khung 4 cạnh `┌─┐` bằng thanh dọc trái `│ ` kèm nhãn ngôn ngữ gọn và tô màu cú pháp tuyến tính cho 9 nhóm ngôn ngữ phổ biến; kéo chuột copy không bao giờ dính viền phải.
2. **Diff có chiều sâu:** Dual gutter `old new │` khi đủ rộng (`>= 60` cột), single gutter `45..60`, gọn `< 45`, nền `diff_add_bg`/`diff_del_bg` đồng bộ cho cả 8 preset, cộng màu nền nhấn mạnh phần sửa nội dòng (`diff_add_hi_bg`/`diff_del_hi_bg`).
3. **Header / Footer priority-collapse & Elevated Composer:** Không bao giờ cắt giữa metric (kiểu `ctx 18...`); composer nổi trên nền `surface_elevated` với đường viền trên mang màu trạng thái (`accent` khi rảnh, `warning` khi bận/steer) và prompt `❯ `.
4. **Live Activity Side Rail (`>= 120` cột, kiểu Hermes):** Thanh bên phải rộng 28 cột (+ 1 cột hairline `│`, chừa `>= 91` cột cho transcript + composer), bật/tắt bằng `Alt+L` hoặc `/rail`, tự ẩn ở welcome, màn `< 120` cột hoặc khi mở modal.
5. **MehhCat Welcome & Modal polish:** Nâng cấp màn chào thành bố cục card `surface_elevated` 2 cột giữ nguyên mèo `13×6`, nhịp ngủ rời rạc và mọi vùng bấm; tinh chỉnh header/badge của `ToolApproval` và `/jobs` giữ nguyên contract 12 dòng.

### Non-Goals
- Không thêm `ratatui`, `syntect`, `tree-sitter` hay bất kỳ Cargo dependency mới nào.
- Không sửa print mode, JSON mode, sandbox, execpolicy hay logic runtime cốt lõi của `mehh-coding-agent`.
- Không giữ song song skin cũ phía sau feature flag/setting (theo `.agents/design-principles.md` #1: một đường UI duy nhất).
- Không thêm vòng lặp poll animation khi rảnh.

### Anti-Goals
- Không đưa supplementary emoji (`>= U+10000`) vào source code trong `crates/`.
- Không có viền phải `│` trên fenced code block.
- Không rò chuỗi SGR khi `NO_COLOR` / `TERM=dumb` hoặc làm hỏng fallback `Ansi16` trên Windows.
- Không làm gãy click-region mapping theo display cell, chống blind keypress ở `ToolApproval`, hoặc layout 12 dòng của `ToolApproval`.

---

## Approaches Considered

| Hướng | Tóm tắt | Đánh đổi | Quyết định |
|---|---|---|---|
| **A · Claude Air** | Tối giản tối đa: composer kẻ ngang, code thanh trái, ẩn toàn bộ trạng thái nền vào `/jobs`. | Sạch và ít sửa test nhất, nhưng thiếu tầm nhìn trực tiếp vào subagent/shell nền trên màn hình rộng. | Loại |
| **B · Mehh Studio** | Transcript/code/diff sạch kiểu Claude Code + Live Activity Rail bên phải kiểu Hermes từ `>= 120` cột (tự gọn xuống chip khi `< 120` cột). | Cân bằng tốt nhất giữa đọc code sướng mắt và kiểm soát đa tác vụ; giữ gọn trên terminal `52..119` cột. Chia 4 phase rõ ràng. | **Đã chọn** |
| **C · Hermes Deck** | Dashboard đầy khung/chip, pane phải dày thông tin, card tiêu đề cho mọi block. | Rất rõ trên SSH/tmux rộng nhưng nặng chrome ở `<= 80` cột và xung đột nhiều test hiện hữu. | Loại |

---

## Architecture & Phased Plan

### Phase 1 — Theme Tokens, Zero-Dep Syntax Highlighter, Copy-Safe Code & Tinted Diffs (`mehh-tui` + `transcript.rs`)
1. **Theme (`crates/mehh-tui/src/theme.rs`):**
   - Thêm 8 token tùy chọn với `#[serde(default)]` đồng bộ ở đủ **6 điểm**: `struct Theme` (`97-133`), `dark()` (`491-520`), `light()` (`523-552`), `from_name()` (`562-596` — map đủ cả 8 token mới + tinh chỉnh `diff_add_bg`/`diff_del_bg` đồng bộ cho cả 6 dark preset), `with_color_profile()` (`700-735` — tách helper `for_each_token_mut` / exhaustive destructure để không bao giờ bỏ sót token mới khi hạ cấp màu), và `apply_json_value()` (`918-942` qua `apply_color!`).
   - 8 token mới: `syn_keyword`, `syn_function`, `syn_string`, `syn_type`, `syn_number`, `syn_comment`, `diff_add_hi_bg`, `diff_del_hi_bg`.
   - **Giữ nguyên** giá trị chính xác của `Theme::dark().surface_elevated`, `Theme::light().surface_elevated`, và `Theme::dark().user_bg` (`tests/render.rs:197`).
   - Guard nền trên `ColorProfile::Ansi16` (vì `rgb_to_ansi16` gom cả `(30,32,40)` lẫn `(22,43,32)` về SGR `40` — bỏ nền `surface_elevated` trên `Ansi16` khi gây mất phân tách, giữ highlight fg). Mở rộng `theme.rs:1232` để assert toàn bộ 32 token rỗng dưới `ColorProfile::None`.
2. **Syntax Highlighter (`crates/mehh-tui/src/syntax.rs`, mới):**
   - Lexer tuyến tính O(n) theo dòng, **khởi tạo state mới cho từng `CodeBlock`** (không giữ state xuyên block trên `MarkdownRenderState`, bảo đảm tương thích 100% với incremental streaming split ở `crates/mehh-interactive/src/render/markdown.rs:468-477`).
   - **Không gọi `theme.fg(...)`** (vì phát `\x1b[0m` sẽ xóa mất nền `surface_elevated` trên khoảng trắng/dấu câu giữa các token): chỉ phát SGR fg-only (`\x1b[39m` khi kết thúc token hoặc re-apply `bg` sau reset). Khi `theme.color_profile == ColorProfile::None`, trả nguyên text không bọc SGR.
   - Nhóm ngôn ngữ hỗ trợ (map cả alias ngắn như `rs`, `ts`, `tsx`, `js`, `jsx`, `py`, `sh`, `bash`, `ps1`, `yml`): Rust, TypeScript/JavaScript, Python, Go, Shell/Bash/PowerShell, JSON, TOML/YAML, SQL, C/C++. Ngôn ngữ không nhận diện rơi về màu `theme.md_code` thuần.
3. **Copy-safe fenced code block (`crates/mehh-tui/src/components/markdown.rs:607-720`):**
   - **Xóa hẳn** toàn bộ nhánh vẽ khung 4 cạnh (`middle_w`, `inner_w`, `right_dashes`, `pad`, viền phải `│`, `bottom`, và 9 lần dùng `self.border_color` trong `handle_code_block_event`) — không giữ fallback boxed cũ (Principle #1).
   - Đổi guard `if effective_w < 5` (`627`) thành **`if effective_w < 3`** (overhead thanh dọc trái `│ ` là 2 cột).
   - Render dòng header nhẹ `│ <lang>` (hoặc bỏ nhãn nếu không có lang) + từng dòng code với prefix `│ ` (`theme.border_accent`) + nội dung đã highlight trên nền `theme.surface_elevated` (chỉ khi `color_profile != ColorProfile::None`). **Không** pad khoảng trắng thừa đến cuối dòng, **không** chèn viền phải `│`, **không** dùng `\x1b[K`, và **không** chèn dòng rỗng đầu/cuối vào `block_lines` (tránh phá `md_blocks_need_blank_sep` ở `render/markdown.rs:594`).
   - Vì `AnsiCodeTracker::write_line_end_reset` (`ansi.rs:630-647`) không reset fg/bold/italic, **mỗi dòng code vật lý sau `wrap_text_with_ansi` bắt buộc kết thúc bằng `self.reset`** để màu syntax không rò sang cột `│` của Side Rail.
   - Giữ nguyên khung `┌ ┬ ┐` / `└ ┴ ┘` của bảng Markdown. Cập nhật assertion tại **`markdown.rs:1610`** từ `starts_with("│ - ┌")` sang `starts_with("│ - │")`.
4. **Tinted Diff nâng cao (`crates/mehh-interactive/src/render/transcript.rs:33-122`):**
   - Trong `emphasize_change`, kết hợp nền nhấn (`diff_add_hi_bg` cho `+`, `diff_del_hi_bg` cho `-`) + `bold_open()`, và **chỉ đóng bằng `format!("{}{}", theme.bold_close(), line_bg)`** khi `!hi_bg.is_empty()` — tuyệt đối không phát `\x1b[0m` hoặc `\x1b[49m` làm mất tint/fg phần còn lại của dòng.
   - Guard các dòng header `---`/`+++` không làm tăng biến đếm `old`/`new` trên diff nhiều file (`transcript.rs:65-72`).
   - Dual gutter `old new │ ` khi `transcript_width >= 60`, single gutter khi `45..60`, gọn dấu `+`/`−` khi `< 45`.
   - Giữ dòng tóm tắt `+{added}  −{removed}` (thêm connector `⎿` nhẹ), giữ `Alt+O` expand/collapse.

### Phase 2 — Priority-Collapse Header/Footer, Elevated Composer, Transcript & Welcome (`mehh-interactive`)
1. **Helper `fit_priority_segments` trong `crates/mehh-interactive/src/render.rs`:**
   - Chọn segment vừa `width` theo độ ưu tiên nguyên rồi **emit trực tiếp qua `SpanLineBuilder` + `left_right_rendered`** (không tạo builder ANSI/`ClickRegion` thứ hai song song — Principle #1).
   - Đảm bảo ở `40..160` cột không còn cắt cụt `ctx 18%` hay mất `/help`.
   - **Khi `rail_visible == true` (`>= 120` cột):** bỏ trùng lặp các metric đã hiện trên rail (`tokens`, `cost`, `branch`, `sandbox`, `turn_edits`) khỏi footer — giữ gọn `think · ctx % bar` + `Alt+O diff · Alt+J jobs · Alt+L rail · /help`. Khi `rail_visible == false`, hiển thị đầy đủ theo thứ tự ưu tiên của `fit_priority_segments`.
   - **Cập nhật có chủ đích `tests/events.rs:174-192`:** ở `120×24` (`rail_visible == true`), assert `cost unknown` / `$0.0000` trên toàn frame (nằm trong rail) và giữ assert trên dòng footer khi `< 120` hoặc khi tắt rail.
2. **Header (`render.rs:588-720`):**
   - Nền `surface_elevated` mảnh (hoặc không nền khi `NO_COLOR`), gồm: `mehhcat::face` + `mehh`, chip model (click `OpenModelPicker`), chip workflow, permission badge (click `OpenModePicker`), chip compact `N jobs` từ **`jobs::active_job_rows`** khi `< 120` cột và có tác vụ đang chạy (click `ClickAction::OpenJobs`), session switcher + `[+ new]`, và **`cwd_compact` (dùng `state.cached_compact_cwd`)** là segment ưu tiên thấp (vẫn hiện ở `80` cột, giữ pass `tests/events.rs:4538-4569`).
   - Giữ row 1 (`git`/`edits`/`turn avg tok/s` dùng `state.turn_output_start`) khi `!rail_visible` (giữ pass `tests/ui_waves.rs:143-155`); khi `rail_visible == true`, ẩn các metric trùng (`git`, `edits`, `agents`) và chuyển/giữ `turn avg tok/s` gọn trong rail `CONTEXT` hoặc header để không tạo state chết.
   - Giữ chính xác `ClickRegion` theo `visible_width` sau sanitize/truncate.
3. **Elevated Composer (`render/dock.rs:534-580`):**
   - Thay `BorderedBox` `BorderStyle::Rounded` nặng của prompt dock bằng: 1 dòng viền trên mảnh (`▀`/`─`) đổi màu theo trạng thái (`border_accent` rảnh, `warning` bận/steer, `border_muted` hẹp), các dòng `Editor` trên nền `surface_elevated`, và dòng hint mảnh bên dưới.
   - **Không thêm `"❯ "` lần hai** vì `Editor` production đã đặt `.with_prefix(" ❯ ")` tại `events/mod.rs:981` (tránh lỗi `❯  ❯ ` và lệch `Editor::last_render_width`).
   - **Giữ nền `surface_elevated` xuyên suốt `\x1b[0m` nội bộ** do `Editor::render_with_options` phát ra (placeholder, paste marker, reverse-i-search) bằng cách thay `\x1b[0m` → `\x1b[0m{surface_elevated}` trước khi pad đủ `left_w` và chốt bằng `theme.reset()`.
   - **Tách helper `clamp_eol_cursor_marker`** từ `crates/mehh-tui/src/components/basic.rs:149-179, 272-304` (dùng chung trong `mehh-tui`) và gọi trên dòng composer trước khi ghép vào rail — ngăn con trỏ EOL ở cột `left_w` đảo màu cột `│` của Side Rail (`\x1b[7m│\x1b[27m`), đồng thời dọn bỏ phần xử lý `CURSOR_MARKER` bị bỏ rơi trong `BorderedBox`.
   - **Xóa hẳn** biến `dock_title` và đổi tên `inner_dock_w` → `ac_inner_w` chỉ dùng cho `ac_box`.
   - Giữ hiển thị `Ln X · Y lines · Col Z` khi `editor.lines.len() > 1` (`ui_waves::approval_and_input`).
   - Giữ nguyên khung popup autocomplete và modal `ToolApproval`/Settings (`tests/events.rs:1531`, `tests/state.rs:5878` không đổi); **cập nhật có chủ đích** assertion `╭`/`╰` trên prompt dock không modal trong `tests/mehhcat.rs:239`.
4. **Transcript (`render/transcript.rs` & `render.rs:512-545`):**
   - `render_user_turn`: thanh trái `▎ ` màu `theme.user_prefix` + nền `theme.user_bg` nhẹ; **giảm `max_body_w` và `pad` thành `width.saturating_sub(2)`** (xử lý gọn `width == 1`) để giữ `visible_width(l) == width` (`tests/render.rs:191`).
   - Thinking collapsed: `▸ Thought` / `Thinking` giữ đúng chuỗi test `Thinking` và gợi ý `Ctrl+T`.
   - ToolCall: giữ nhánh `├─ ` / `└─ ` + `status_icon` (`⠋`/`✓`/`✗`/`◌`) + thời gian; thêm `⎿ ` nhẹ cho preview/diff.
5. **MehhCat Welcome (`render/mehhcat.rs:59-166`):**
   - Giữ `theme.border` làm màu divider chuẩn cho Welcome (`mehhcat.rs:139`) và đường ngăn Side Rail để không biến token này thành dead code.
   - Khi `width >= 80 && !picker_open`: card 2 cột trên nền `surface_elevated` gồm logo `13×6` + đúng 4 dấu cách trước metadata bên trái và `Quick start` (`/connect`, `/model`, `/sessions`, `/settings`, `/help`) bên phải, kèm 1 dòng phụ gọn trạng thái session gần nhất / workflow. Giữ nguyên truncation ASCII `"..."` (`tests/mehhcat.rs:84-90`).
   - Khi `52 <= width < 80` hoặc `picker_open`: giữ layout gọn 1 cột và hàng link bên dưới (`tests/mehhcat.rs:190`).
   - Bảo đảm không tràn chiều cao ở `height == 17` (`mehhcat_welcome_exact_52x17_breakpoint`) và onboarding `height == 23`; giữ nguyên `next_delay` (21.16s rồi ngủ).

### Phase 3 — Live Activity Side Rail (`>= 120` cột) & Modal Polish (`mehh-interactive` + `mehh-tui`)
1. **Nguồn dữ liệu chuẩn (1 đường duy nhất — Principle #1):**
   - Tách `pub(crate) fn active_job_rows(state: &InteractiveState, session: &AgentSession) -> Vec<JobRow>` trong `crates/mehh-interactive/src/jobs.rs` (tái sử dụng `job_rows` để giữ đúng tên shell người đọc như `"bash"` và khử trùng ID) — dùng chung cho `/jobs`, header chip và `rail.rs`.
   - Tách `sandbox_badge(session, theme) -> Option<(&'static str, &str)>` dùng chung giữa `render_footer` và `rail.rs`, giữ nguyên chuỗi `[sb:ro+net]` (`tests/commands.rs:360-366`) và click `ClickAction::OpenSandboxStatus`.
2. **Side Rail (`crates/mehh-interactive/src/render/rail.rs`, mới):**
   - Bề rộng cố định **28 cột** + **1 cột separator** `│` (tổng 29 cột).
   - **Phạm vi dọc:** chạy toàn chiều cao **từ ngay dưới header đến ngay trên footer** (song song cả vùng transcript lẫn composer/autocomplete). Chiều rộng pane trái `left_w = width - 29` (`>= 91` cột).
   - **Gộp 1 helper row-stitch duy nhất trong `compose_frame_with_regions` (`render.rs:1105-1155`):** fit mỗi dòng pane trái về đúng `left_w` (reset SGR trước khi pad — `tests/render.rs:384`), gắn 1 cột separator/scrollbar (`┃`/`│` dọc transcript khi scrollable, `│` tĩnh dọc dock/khi không scroll), rồi nối 28 cột rail khi `rail_visible == true` xuyên suốt transcript + dòng đệm + scroll pill + bottom dock. Khi `rail_visible == false`, giữ `transcript_width = width - 1`.
   - Điều kiện hiển thị: `width >= 120 && state.side_rail_visible && !mehhcat::show_welcome(state, editor) && !(state.selector.is_some() || state.has_tool_approval())`.
   - Thêm `side_rail_visible: bool` (mặc định `true`) vào `InteractiveState`. Ghi nhận `transcript_width` + `rail_visible` + `thinking_expanded` + `hide_thinking` (+ `tools_expanded`) vào `layout_sig` (`render.rs:1027`) để toggle `Alt+L` ở `width == 120` reset `growth = 0` và không lệch `scroll_anchor`. (`CachedTranscriptEntry` đã tự invalidate theo `entry.width == transcript_width`.)
   - **Tọa độ & giới hạn `ClickRegion`:**
     - `ScrollToBottom` pill (`render.rs:1076-1088`) và `render_bottom_modal_or_dock` (`render.rs:1248`, `dock.rs:658`) nhận `left_w` (không phải `width`) khi `rail_visible == true`.
     - Mọi `ClickRegion` trong rail (`OpenJobs`, `OpenSandboxStatus`) cộng offset ngang `left_w + 1` và dọc `header_lines.len() + rail_row`.
   - 4 mục gọn đọc từ state có sẵn (khi terminal thấp thì cắt dần từ dưới lên: `CHANGED` → `ACTIVITY` → giữ `SESSION` & `CONTEXT`; **zero** blocking FS/git I/O):
     - **SESSION:** model, workflow, git branch (`state.branch_label`), `sandbox_badge` (`OpenSandboxStatus`).
     - **CONTEXT:** % context + `ctx_bar` + token in/out + chi phí (`cost_snapshot()`) + `turn avg tok/s` nếu ẩn khỏi header.
     - **ACTIVITY:** tối đa 4 mục từ `jobs::active_job_rows(state, session)`, click mở `/jobs` (`ClickAction::OpenJobs`).
     - **CHANGED:** tối đa 5 file gần nhất rút từ `TranscriptItem::ToolCall` có `diff.is_some()` + tổng `state.turn_edits` (`+A -D`).
   - Cập nhật `decomposed_frame_helpers_compose_identically_to_render_interactive_frame` (`render.rs:1343-1380`) để kiểm chứng cả `width = 80` (`rail_visible = false`) lẫn `width = 120` (`rail_visible = true`).
3. **Phím tắt, `ClickAction` & slash command:**
   - Thêm `TuiAction::ToggleSideRail` gán `alt+l` trong `crates/mehh-tui/src/keys.rs` (cập nhật `ALL_TUI_ACTIONS` từ `32` -> `33` **và** `assert!((TuiAction::ToggleSideRail as u32) < 64)` tại `keys.rs:273`).
   - Xử lý `TuiAction::ToggleSideRail` trong **`crates/mehh-interactive/src/events/mod.rs:1618-1664`** (không phải `events/input.rs`).
   - Thêm `(TuiAction::ToggleSideRail, "Toggle live activity side rail")` vào `format_hotkeys` (`commands/mod.rs:634-662`) và vào `crates/mehh-cli/tests/wiring_contracts.rs:1007-1015`.
   - Thêm **cả** `"/rail"` lẫn `"/sidebar"` vào `BUILTIN_SLASH_COMMANDS` (`commands/mod.rs:48-87`), ghi cả hai trong `/help` (`commands/mod.rs:750`), và xử lý `"/rail" | "/sidebar"` trong `handle_slash_command` (autocomplete tự đồng bộ qua `builtin_slash_commands()`).
   - Thêm **`ClickAction::OpenJobs`** vào `crates/mehh-interactive/src/state.rs:88-107` và xử lý `ClickAction::OpenJobs => crate::jobs::open(state, session)` tại `crates/mehh-interactive/src/events/input.rs:1080`.
4. **Modal polish (`render/dock.rs`):**
   - Tinh gọn header/badge cho `ToolApproval` (giữ `PERMISSION` / impact label `Shell command` / `File changes` / `Network access` / `Tool request`), `/jobs` và các selector.
   - Giữ **nguyên vẹn** contract 12 dòng của `ToolApproval` (`choices_floor = len.clamp(1, 3) + 2`, preview lệnh trên row 2 khi `inner_preview_max == 2`, `Allow once` + `Deny` trong box selector), khóa chuột khi mở approval (`ClickAction::ApproveToolChoice`), và masking secret khi nhập denial guidance.

### Dead-Code & Principle #1 Cleanup Checklist

**Xóa/gộp bắt buộc trong Phases 1–3:**
- `crates/mehh-tui/src/components/markdown.rs:627-715`: xóa nhánh vẽ khung 4 cạnh của code block (`middle_w`, `inner_w`, `right_dashes`, `pad`, viền phải `│`, `bottom`, 9 chỗ dùng `self.border_color` trong `handle_code_block_event`).
- `crates/mehh-tui/src/components/basic.rs:149-179, 272-304`: tách `clamp_eol_cursor_marker` dùng chung cho composer và bỏ bản trùng bị orphan trong `BorderedBox`.
- `crates/mehh-interactive/src/render/dock.rs:545-576`: xóa `dock_title` và đổi `inner_dock_w` → `ac_inner_w`.
- Gộp 3 đường trùng lặp tiềm ẩn về 1 nguồn chuẩn: `jobs::active_job_rows`, `sandbox_badge()`, `SpanLineBuilder`/`left_right_rendered`, và helper row-stitch + scrollbar trong `compose_frame_with_regions`.

**Tùy chọn — Phase 0 (commit cleanup riêng trước Phase 1 theo Principle #3 cho dead code có từ trước):**
- `crates/mehh-tui/src/components/basic.rs:82-97`: `BorderStyle::{Single, Double, Heavy}` (0 caller toàn workspace).
- `crates/mehh-tui/src/components/basic.rs:369-372`: `Loader::with_theme` (0 caller cả trong test).
- `crates/mehh-interactive/src/render.rs:104-115`: `#[cfg(test)] cap_preview_lines` (0 caller production, kèm re-import ở `lib.rs:56`).
*(Giữ nguyên `BorderedBox`, `RawLines`, `SelectList`, `Loader`, `ModalPanel`, `MarkdownView`, `Editor::with_prefix`, `Editor::render_with_options`, `md_code`, `border_muted`, `theme.border`, `cached_compact_cwd`, `turn_output_start` — tất cả đã xác minh còn caller thật.)*

### Phase 4 — Verification & Guardrails
- `mehh-tui`: test `syntax.rs` cho cả 9 ngôn ngữ + ngôn ngữ lạ + UTF-8/chuỗi không đóng + `ColorProfile::None` (zero SGR) + `Ansi16`; test code block không còn viền phải `│`; test `Theme` JSON override + `NO_COLOR`; test `ToggleSideRail` (`alt+l`).
- `mehh-interactive`: test `fit_priority_segments` ở `40..160` cột; test dual-gutter diff + nền nội dòng không rò/mất tint sau bold; test Live Rail bật ở `120` cột, ẩn ở `119` cột, ẩn khi `show_welcome`/modal, toggle `Alt+L`/`/rail`, click `OpenJobs`; giữ pass `mehhcat` (`52×17`, Unicode click regions), `ui_waves`, `approval` 12 dòng, `commands` theme tokens; xuất/kiểm tra fixture `mehhcat_preview`.
- Chạy xác nhận:
  - `cargo test -p mehh-tui --lib`
  - `cargo test -p mehh-interactive --lib`
  - `cargo clippy --no-deps -p mehh-tui -p mehh-interactive`
  - `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts`

---

## Decisions Settled & What's Left to the Builder

- **Quyết định mặc định đã chốt trong thiết kế (từ demo B + kết quả Builder Check; bạn có thể sửa lại bất kỳ mục nào khi duyệt):**
  - `side_rail_visible` mặc định `true` (chỉ tự hiện từ `>= 120` cột nên màn `< 120` cột vẫn thoáng).
  - Rail rộng cố định `28` cột + `1` cột separator = `29` cột, **chạy toàn chiều cao từ dưới header đến trên footer** (song song cả transcript lẫn composer/autocomplete), tái sử dụng trực tiếp cột separator `│` làm thanh scrollbar (`┃`/`│`) ở vùng transcript.
  - Khi `rail_visible == true`, footer ẩn các metric trùng lặp đã nằm trong rail (`tokens`, `cost`, `branch`, `sandbox`, `turn_edits`), chỉ giữ `think · ctx % bar` + hotkey hints + `/help`.
  - Code block dùng nền `surface_elevated` **chỉ theo độ dài chữ của dòng** (không pad space thừa, không `\x1b[K`, không viền phải `│`) để kéo chuột copy sạch tuyệt đối và không xóa rail.
  - Prompt dock chuyển sang dải `surface_elevated` có viền trên mang màu trạng thái (cập nhật assertion `╭`/`╰` không-modal ở `tests/mehhcat.rs:239`), còn modal Settings / `ToolApproval` giữ nguyên khung bo góc.
  - Welcome giữ đúng 4 dấu cách giữa mèo `13×6` và `model_name` để khớp `tests/mehhcat.rs:82-90` (cập nhật assertion offset ngoài nếu card padding dịch cột).
  - Phím tắt toggle rail là `Alt+L` + lệnh `/rail` (alias `/sidebar`).
  - Rail tắt khi mở `ToolApproval` / modal toàn chiều rộng để tránh che nội dung.
- **Để builder tự quyết:**
  - Bộ mã RGB cụ thể cho 8 token mới ở từng preset (miễn đạt độ tương phản tốt và không rò SGR ở `ColorProfile::None`).
  - Tổ chức helper chi tiết trong `syntax.rs`, `render.rs`, `rail.rs`, `dock.rs`.
  - Giới hạn số dòng/chiều dài chuỗi truncate từng mục trong rail (`Changed`, `Activity`).
  - Chi tiết tô nền `surface_elevated` cho code block khi chạy trên `Ansi16` (có thể bỏ bg nếu xấu trên 16 màu, giữ fg highlight).
