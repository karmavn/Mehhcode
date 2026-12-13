# Kế hoạch Triển khai Tối ưu Thế hệ 2+ — Mehhcode (OPT-01..OPT-16 & Adaptive `harness_profile`) — v5 GO (Ready to Execute)

**Nền tảng codebase**: `HEAD = c3ac4a0` (`Merge branch 'optimize/20261212-supertoiuu'`)
**Trạng thái**: **GO — Sẵn sàng triển khai.** Đã kiểm chứng trực tiếp trên toàn bộ codebase (`mehh-agent`, `mehh-sandbox`, `mehh-tools`, `mehh-coding-agent`, `mehh-cli`) và vá sạch toàn bộ **6 blocker biên dịch/runtime (`F1–F6`) + 6 tinh chỉnh edge-case**, cùng 3 vòng review độc lập trước đó (`7 Critical + 7 Important + 3 Minor`, `9 lỗ hổng nối dây`, `Wave 0 Track 0C Guardrails v2`, và bổ sung `context-mode` / `harness2`).

---

## 1. Quyết định Kiến trúc & Hiệu chỉnh Đã Chốt

1. **Adaptive Scaffolding (`Settings::harness_profile`: `"auto"` | `"minimal"` | `"guided"`, mặc định `"auto"`)**:
   - **Chốt dứt khoát OPT-03 vs `minimal`**: Định dạng `{line_no}#{tag}|{line}` của `ReadTool` **bật mặc định ở mọi profile** (`Auto`, `Minimal`, `Guided`), kèm cờ `raw: true` để lấy văn bản thuần khi cần (chi phí chỉ ~6 bytes/dòng nhưng mở khóa `startAnchor`/`endAnchor` giảm 35–55% output token khi sửa file ngay cả với frontier model).
   - Khác biệt giữa các profile:
     - `minimal`: rút gọn `<rules>` trong `system_prompt.rs`, mặc định chỉ chạy Level 0 syntax check (`<5ms`, tắt Level 1 `cargo check`/`ast.parse` trừ khi user đặt `autoVerify: true`), đặt ngưỡng an toàn OPT-02 cao (**75%**) để ưu tiên model tự dọn qua `context_prune`.
     - `guided`: giữ đầy đủ `<rules>` hướng dẫn, bật Level 0 + Level 1 Auto-Verify (kèm guard an toàn), và OPT-02 Epoch Masking ở ngưỡng **68%**.
     - `auto`: tự động áp profile phù hợp theo model/chế độ; luôn bật OPT-11 (Resource Meter), OPT-12 (`context_prune`), OPT-01 (`call_deferred_tool` + Sticky Lead/Worker), OPT-13 (`auxiliary_model`).
2. **Bỏ phần trùng lặp đã hoàn tất trên `HEAD`**:
   - Streaming Markdown O(delta) trong `crates/mehh-coding-agent/src/interactive/render.rs` (`find_safe_markdown_split_from`, `SplitScanResult::SawRefLinkDef`, `streaming_append_only`) đã xong từ commit `1fbb03a` → không viết lại.
   - Định tuyến compaction/branch summarization sang `worker_model` đã có từ commit `ab63d21` (`AgentSession::summarization_target`, `SummarizationTargetSnapshot`) → OPT-13 chỉ mở rộng thêm `Settings::auxiliary_model` đứng đầu chuỗi fallback `auxiliary_model -> worker_model -> self.model`.
3. **Kế thừa đường dẫn hiện có cho OPT-02**:
   - Nâng cấp trực tiếp trên `prune_oversized_old_tool_results_async` (đã được gọi ở cả Print/RPC tại `agent_session/compaction.rs:331` và Interactive TUI tại `interactive/events/mod.rs:525`).
4. **Quyết định OPT-01 Sticky Lead/Worker**:
   - Triển khai cả `call_deferred_tool` lẫn `Settings::sticky_lead_worker: Option<bool>` (mặc định `true`).
5. **Bất biến bảo mật & Bảng đồng bộ 6 điểm nối dây (bắt buộc ở mỗi Wave)**:
   - Không thêm/nâng cấp dependency trong `Cargo.toml`/`Cargo.lock`.
   - Mọi tool Layer 3 mới (`call_deferred_tool`, `context_prune`, `session_search`, `memory_skill`) phải đồng bộ đủ **6 điểm nối dây**:
     1. `.agents/wiring_manifest.json` (`tracked_registries.workspace_meta_tools`) + explicit `fn is_read_only(&self)`.
     2. `crates/mehh-cli/src/main.rs::parse_tool_list` (`L20`) & `crates/mehh-cli/src/bootstrap.rs::configure_cli_tools_and_flags` (`L279`): xử lý `context_prune`, `session_search`, `memory_skill` song song với `todo` và `subagent` cho `--tools`/`--exclude-tools`/`--no-tools`.
     3. `crates/mehh-coding-agent/src/interactive/events/signals.rs::format_tool_args_summary` (`L32`) & `crates/mehh-coding-agent/src/audit.rs::summarize_tool_args_with_count` (`L512`): thêm nhánh tóm tắt cho `name`/`action`/`targets`/`session_id`/`query`/`section` để TUI card và `audit.jsonl` không hiện target rỗng (lưu ý: `system_prompt.rs::tool_summary` đã được gỡ từ commit `4a0c807`).
     4. `crates/mehh-coding-agent/src/agent_session/tools.rs::codemode_backing_tools` (`L44`): loại tường minh `call_deferred_tool`, `context_prune`, `memory_skill` khỏi `CodemodeTool` (chống nested state/approval); `build_subagent_tool` & `SubagentTool::filter_tools_for_mode`: loại tường minh `call_deferred_tool`, `context_prune`, `memory_skill`.
     5. `SettingsManager::merge` (exhaustive, không dùng `..`), `ToolRuntimeOptions` (exhaustive — nhớ cập nhật luôn chỗ dùng `..Default::default()` tại `crates/mehh-cli/src/main.rs:49::resolve_cli_tools_with_web_and_undo`), `SubagentTool::clone_for_child` + `build_subagent_tool` (exhaustive), và `interactive/commands/{settings_ui.rs,autocomplete.rs}` (chỉnh được 4 setting mới qua `/settings` + cập nhật `copy_toggle`).
     6. Pass đủ 3 suite: `workspace_guardrails`, `anti_drift_guardrails`, `wiring_contracts`.

---

## 2. Sơ đồ Phụ thuộc Triển khai (Wave 0 + Wave 1–4)

```mermaid
flowchart LR
    subgraph W0["Wave 0 (Dọn nền & Tự bảo vệ — Vá C1–C5, I2–I6, M1–M6 & Guardrails v2)"]
        W0_CLI["Track 0A: CLI --help, open_session_checked, RPC & Warnings"]
        W0_TUI["Track 0B: TUI Alt+M CycleModel, /resume, Drain Race & Async"]
        W0_GUARD["Track 0C: Self-Enforcing Guardrails v2 (Type Locks + 5 Contract Tests)"]
    end
    subgraph W1["Wave 1 (P0 — 1B song song; 1A -> 1C -> 1D tuần tự hoặc tách worktree)"]
        OPT05["OPT-05: TUI item_revisions & Async I/O"]
        OPT04["OPT-04: Semantic Shell Capture"]
        OPT01["OPT-01: Deferred Call & Sticky Lead/Worker"]
        OPT11_13["OPT-11/13 + harness_profile + timeout hint"]
    end
    subgraph W2["Wave 2 (P0 — 2 Track song song L2 / L3)"]
        OPT03["OPT-03: Hash-Anchored Read, 3-Tier Edit & Patch Guard"]
        OPT02_12["OPT-02 + OPT-12: context_prune + Epoch Masking"]
    end
    subgraph W3["Wave 3 (P1 — 4 Track độc lập)"]
        OPT07_16["OPT-07 + OPT-16: Shared Index, Grep, RepoMap, web_fetch intent & /session stats"]
        OPT06["OPT-06: Adaptive Batch-Aware Post-Edit Verify"]
        OPT09["OPT-09: Subagent Handoff & Batch Cache"]
        OPT14_15["OPT-14/15: session_search (+spill) & Evidence-Backed memory_skill"]
    end
    subgraph W4["Wave 4 (P1/P2 — Core Runtime & Sandbox)"]
        OPT08["OPT-08: Speculative ToolCallEnd (mehh-agent)"]
        OPT10["OPT-10: Session Proxy Pool & Fast Win Shell"]
    end

    W0_TUI --> OPT05
    W0_CLI --> OPT11_13
    W0_GUARD --> OPT05
    W0_GUARD --> OPT01
    W0_GUARD --> OPT11_13
    OPT05 --> OPT02_12
    OPT11_13 --> OPT02_12
    OPT04 --> OPT06
    OPT01 --> OPT06
    OPT01 --> OPT09
    OPT01 --> OPT08
    OPT03 --> OPT07_16
    OPT06 --> OPT10
    OPT11_13 --> OPT06
    OPT02_12 --> OPT07_16
```

---

## 3. Chi tiết Thiết kế từng Wave

### Wave 0 — Dọn nền & Vá Lỗi Đứt dây Hiện hữu (Bắt buộc trước Wave 1)

*(Lưu ý: `I1` `state.items.push` & nửa sau `I3` `append_prompt_history`/`autocomplete.rs` thuộc **OPT-05 (Wave 1A)**; nửa đầu `I6` `read_grep_file_bounded` thuộc **OPT-07 (Wave 3A)** — không lặp lại ở Wave 0.)*

#### Track 0A — Vá Critical CLI, RPC & Provider Security (C1, C5, I4, I6, M1, M5, M6)
- **C1 (`crates/mehh-cli/src/lib.rs::CliArgs`)**: Khớp lại toàn bộ chuỗi `help` sai chuẩn so với `main.rs`/`tool_inspection.rs`/`system_prompt.rs`/`session/storage.rs`/`mehh-tui`:
  - `--permission-mode`: đổi sang `auto, smart_approve (smart), approve, chat`.
  - `--approve`: bỏ câu `"Approve workspace trust..."`, ghi rõ chỉ auto-approve tool calls trong session mà **không** cấp workspace trust.
  - `--export`: đổi `"standalone HTML"` → `"JSONL"`.
  - `--list-models`: bỏ `"as JSON lines"` (in text `{provider}/{id} - {name} ({context_window} tokens)`).
  - `--no-context-files`: bỏ `MEHH.md`, ghi đúng `AGENTS.override.md / AGENTS.md / CLAUDE.md`.
  - `--sandbox`: đổi `off` → `full-access`.
  - `--models` (`lib.rs:230`): đổi `"for Ctrl+P cycling"` → `"for Alt+M model cycling"` (do `ctrl+p` đang gắn cố định vào `TuiAction::HistoryPrev` trong `crates/mehh-tui/src/keys.rs:360` & `editor.rs:2498`).
- **C5 (`crates/mehh-coding-agent/src/session/storage.rs`, `rpc/mod.rs:735-770`, `interactive/commands/mod.rs`)**:
  - **[F4] Không chặn nhầm `~/.mehh/sessions/` lẫn `--session-dir <custom_dir>`**: Tạo một cổng mở session dùng chung duy nhất `SessionManager::open_session_checked(raw_path, cwd, active_session_dir, path_policy, trusted)` cho **cả Interactive `/import` lẫn RPC `"switch_session"`**:
    1. Resolve đường dẫn tương đối theo `session.cwd`.
    2. Cho phép mở nếu file đích (kiểm tra **`std::fs::symlink_metadata`** trên chính file đích để chặn symlink lách sang `~/.mehh/agent/auth.json`) là con trực tiếp non-symlink `.jsonl` của `session_dir_for_cwd(&session.cwd)` **hoặc** thư mục session hiện hành (`session.session().file_path().and_then(Path::parent)` để không tự chặn `--session-dir`), và tuyệt đối không thuộc `~/.mehh/agent/*`.
    3. Với mọi path nằm ngoài các thư mục session hợp lệ trên: bắt buộc vượt qua **cả** `path_policy.validate(&path)` lẫn `!is_protected_resolved_path(...)`.
- **I4 (`session/types.rs`, `agent_session/mod.rs`, `rpc/mod.rs`, `interactive/commands/mod.rs`, `interactive/commands/settings_ui.rs`)**:
  - **[Fix Lazy-Session & Test]**: Tuyệt đối **không** ghi `SessionEntryKind::ModelChange` / `ThinkingLevelChange` bên trong setter thô (`set_model` / `set_thinking_level`) vốn được gọi lúc khởi động bởi `bootstrap.rs:497` (`apply_cli_thinking_override`), tránh làm hỏng `init_lazy_with_id` (`storage.rs:805`) tạo file `.jsonl` rỗng và lệch `entries().len()`. Chỉ ghi từ các lệnh đổi chủ động của user (`/model`, `/thinking`, `Alt+M` `CycleModel`, **`set_session_thinking_level` và `cycle_session_thinking`** khi click pill footer, RPC `set_model`/`set_thinking_level`/`cycle_model`) khi giá trị thực sự thay đổi **và** `!session.entries().is_empty()`.
  - Gọi `session.take_warnings()` và trả về trong RPC `"compact"` (`rpc/mod.rs:450`) để không rò sang `"prompt"` tiếp theo.
  - **[F1 — Sync-safe bounded queue + EOF signal]**: Trong RPC `"prompt"` (`rpc/mod.rs:214`), `on_event` là closure đồng bộ `Arc<dyn Fn(AgentEvent) + Send + Sync>` nên không thể `.await` còn `blocking_send` trên Tokio worker thread sẽ panic. Thay bằng `Arc<(std::sync::Mutex<RpcEventQueue>, tokio::sync::Notify)>` với `RpcEventQueue { events: VecDeque<AgentEvent>, closed: bool }` giới hạn `MAX_QUEUED_OUTBOUND_EVENTS`: khi đầy chỉ drop `AgentEvent::MessageUpdate` cũ nhất và **luôn giữ** mọi boundary/terminal event (`AgentStart`, `AgentEnd`, `TurnStart`, `TurnEnd`, `MessageStart`, `MessageEnd`, `ToolExecutionStart`, `ToolExecutionEnd`); **sau khi `run_with_concurrent_commands` trả về và trước `drain_handle.await`, đặt `closed = true` rồi gọi `notify.notify_one()`** để task xả event thoát sạch thay vì treo vĩnh viễn.
- **I6 (`crates/mehh-tools/src/web/providers.rs:65`)**: Trả `ProviderError::BadRequest` (chỉ dẫn dùng `search_mehh` / `HttpProviderExecutor`) hoặc tách `execute_search_with_policy` trên nhánh `ProviderId::Mehh` để fail-closed (đã kiểm chứng không có unit test nào gọi trực tiếp `execute_search(..., ProviderId::Mehh, ...)`).
- **M1 (`crates/mehh-coding-agent/src/trust.rs:180`)**: Gỡ `.mehh/models.json` khỏi `dir_has_local_trust_targets` (vì `models_config.rs` chỉ đọc `~/.mehh/agent/models.json`).
- **M5 (`crates/mehh-coding-agent/src/rpc/mod.rs:520-527`)**: Đảo thứ tự rollback trong `"cycle_model"` — gọi `set_api_key` / `set_explicit_api_key` **trước** `set_worker_api_key(prev_worker_api_key)` để không ghi đè mất `worker_api_key` khi cùng provider.
- **M6 (`crates/mehh-coding-agent/src/models_config.rs:619`)**: Ở `lookup_provider_api_key`, kiểm tra trùng khóa provider không phân biệt hoa/thường fail-closed giống `ModelRegistry::load_with_path`.

#### Track 0B — Vá Critical TUI Wiring, Race Condition & Async Hot-Path (C2, C3, C4, I2, I3, I5, M2, M3, M4)
- **C2 (`crates/mehh-tui/src/keys.rs`, `crates/mehh-coding-agent/src/interactive/{events/mod.rs,commands/mod.rs,render.rs}`)**:
  - **[Fix Phím tắt & Rollback]**: Thêm `TuiAction::CycleModel` gắn mặc định vào `alt+m` trong `Keybindings::default_bindings()` (tránh đụng `ctrl+p` đang là `HistoryPrev` tại `keys.rs:360` & `editor.rs:2498`), hiển thị trong `format_hotkeys` **và block `Keybindings:` trong `/help`** (`commands/mod.rs`).
  - Khi nhận `TuiAction::CycleModel`: chặn nếu `state.is_busy` (giống `/model`); gọi `session.cycle_model()` + `ensure_api_key(None).await`; nếu `ensure_api_key` lỗi thì rollback đầy đủ `(model, provider, api_key, worker_api_key, thinking_level, thinking_explicitly_off, has_explicit_api_key)` theo đúng thứ tự an toàn của M5 (`set_api_key`/`set_explicit_api_key` trước `set_worker_api_key`), cập nhật status/state.
- **C3 (`crates/mehh-coding-agent/src/interactive/commands/mod.rs:1401`) [F4]**: Trong nhánh `"/sessions" | "/resume"`, vì autocomplete chèn UUID `sum.id` chứ không phải đường dẫn `.jsonl`, khi có `arg`/`full_arg` cần tra trước `list_sessions_in_dir(active_session_dir)` rồi mới fallback `list_sessions(&session.cwd)` (đồng bộ với `--session-dir`) để khớp exact/prefix `sum.id` (giống `crates/mehh-cli/src/main.rs:435::resolve_resume_path`) rồi mới mở qua `open_session_checked`; không có `arg` mới mở `open_session_switcher`.
- **C4 (`crates/mehh-coding-agent/src/interactive/events/mod.rs:1024-1251`)**: Rút đoạn drain signal lặp 3 lần (`Event::Mouse` / `Event::Paste` / `Event::Key`) thành **1 helper duy nhất**: chỉ gọi `mcp_manager.drain_pending_startup(...)` **1 lần** và đặt **sau** `apply_running_transition(...)` để `pending_startup_prompt` không bị signal cũ ghi đè `turn_running = false`.
- **I2 (`crates/mehh-coding-agent/src/interactive/events/signals.rs:848-916`)**: Gọi `state.bound_items_after_compaction()` ngay trong nhánh `AgentSignal::ReadyForTurn` sau khi `apply_prepared_compaction_async` thành công.
- **I3 (`signals.rs:724`, `events/mod.rs:1830`, `agent_session/prompt.rs`, `interactive/events/tasks.rs`) [F2]**:
  - Tách phần cleanup UI khỏi persistence ở `AgentSignal::Finished`: `handle_agent_signal_async` gọi `session.finish_prompt_async(&messages).await`, còn nhánh `Finished` trong hàm sync `apply_agent_signal` chỉ giữ cho `#[cfg(test)]` (hoặc gọi `finish_prompt_blocking_sync`) để không lỗi biên dịch khi khóa `finish_prompt` ở Track 0C.
  - Đổi `session.apply_tree_navigation(...)` tại `StartTreeNavigate` (`events/mod.rs:1830`) sang `session.apply_tree_navigation_async(...).await`.
  - Vì `prepare_prompt_content` và `start_turn` đều là `fn` đồng bộ nên không `.await spawn_blocking` bên trong; thay vào đó **warm `moim_file_cache` bằng `spawn_blocking` ngay trong `start_turn_preparation` (`tasks.rs`)** để `prepare_prompt_content` đọc bản đã warm từ RAM.
- **I5 (`interactive/events/{signals.rs,input.rs}`, `interactive/commands/settings_ui.rs`)**:
  - Tách single source of truth `can_auto_scope_approval(tool_name, args, cwd) -> bool` dùng chung cho cả lúc dựng option `Allow for session (a)` / `Always allow (A)` trên popup duyệt (`signals.rs`) lẫn lúc lưu rule trong `build_scoped_approval_rule` (`input.rs`).
  - Sửa `permission_rule_status_message` hiển thị rõ phạm vi hẹp thực tế (`arg_prefix` / `path_glob`) thay vì `"always allow tool 'bash'"`.
- **M2, M3, M4**:
  - **M2**: Xóa nhánh dead code `summarize: false` trong `StartTreeNavigate` (`events/mod.rs:1824`).
  - **M3**: Trong `preprocess_prep_signal` (`signals.rs:1536`), quét lùi từ cuối transcript (dùng `TranscriptLog::pop_last_matching(...)`) để xóa đúng bubble `TranscriptItem::User` tương ứng kể cả khi có `SystemMessage` bất đồng bộ xen vào.
  - **M4**: Ẩn `"auto"` khỏi `mode_values` trong `build_settings_list_with_themes` (`settings_ui.rs:467`) khi untrusted hoặc `--no-approve` (đồng bộ với `/mode`).

#### Track 0C — Self-Enforcing Guardrails v2 (Type-System Locks + 5 Behavioral Contract Tests)
- **Tầng 1 — Khóa bằng Rust Type System & Single Source of Truth (lỗi sẽ trượt ngay lúc compile)**:
  1. **`TranscriptLog` encapsulation + chuyển đổi 187 call site (diệt tận gốc I1 & M3)**: Thay `pub items: Vec<TranscriptItem>` + `item_revisions: Vec<u64>` trên `InteractiveState` bằng `struct TranscriptLog` (giữ private `items` và `revisions`), **`impl Deref<Target = [TranscriptItem]>` và `impl Index<usize>`** (để giữ nguyên mọi call site/test đọc `state.items.len()/iter()/last()` mà vẫn chặn biên dịch mọi `state.items.push(...)`), chỉ cấp các phương thức đột biến `push()`, `pop()`, `truncate()`, `clear()`, `replace()`, `get_mut(idx)` (tự bump revision), và `pop_last_matching(...)`. **Chuyển luôn toàn bộ ~187 call site `state.items.push(...)` trong `interactive/{commands,events}/` sang `state.push_item(...)` (giữ nguyên 6 chỗ local `Vec` ở `auth.rs:330,358,361,619,622,630`) và `tests.rs` `state.items.clear()` → `state.clear_items()` ngay trong Track 0C** để Wave 0 biên dịch và pass test trọn vẹn.
  2. **Khóa visibility đường sync trên Tokio hot path (diệt tận gốc I3) [F2]**: Thu hẹp `finish_prompt` (hoặc tách nhánh `Finished` ở `apply_agent_signal` sang `#[cfg(test)]`) và `apply_tree_navigation` thành `#[cfg(test)]` hoặc đổi tên rõ `*_blocking_sync`, ép mọi đường production trong `interactive/` và `rpc/` phải gọi `*_async`.
  3. **Single Source of Truth cho 3 điểm hay drift [F3]**:
     - Định nghĩa sẵn toàn bộ chuỗi `pub const CLI_HELP: &str` ngay cạnh `FromStr` (ví dụ `PermissionMode::CLI_HELP`, `SandboxPolicy::CLI_HELP`, `NetworkMode::CLI_HELP`) để truyền thẳng `#[arg(help = PermissionMode::CLI_HELP)]` vào `CliArgs` (không dùng `concat!` với const khác crate vì macro `concat!` chỉ nhận string literal).
     - `SessionManager::open_session_checked(...)` dùng chung cho `/import` và RPC `"switch_session"`.
     - `can_auto_scope_approval(...)` dùng chung cho approval popup và `build_scoped_approval_rule`.
  4. **Exhaustive Destructuring Gate**: Giữ destructure toàn bộ field không dùng `..` ở `SettingsManager::merge`, `ToolRuntimeOptions`, `SubagentTool::clone_for_child`, và `AgentSession::on_session_switched`.
- **Tầng 2 — 5 Behavioral Contract Tests trong `wiring_contracts.rs`, `anti_drift_guardrails.rs` & `workspace_guardrails.rs`**:
  1. **CLI `--help` Self-Parse Contract**: Render `CliArgs::command().render_long_help()`, tự tách và gọi `FromStr::from_str` kiểm tra 100% giá trị gợi ý của `--mode`, `--permission-mode`, `--thinking`, `--sandbox`, `--sandbox-net`, `--sandbox-backend` đều hợp lệ; cấm các từ khóa ngoại lai (`accept-edits`, `bypass`, `standalone HTML`, `MEHH.md`, `Ctrl+P cycling`).
  2. **Cross-Surface Security Parity Matrix**: Bắn cùng bộ input nguy hiểm (`untrusted cwd`, `--no-approve`, out-of-cwd, `.env`, `.ssh`, `auth.json`, `NeverAllow`) qua 4 bề mặt: Direct Tool, Interactive (`/import`, `/export`, `/undo`, `/mode`, `/settings`), RPC (`switch_session`, `bash`, `prompt`, `compact`), và Subagent / Codemode / `call_deferred_tool` — mọi bề mặt phải fail-closed đồng nhất.
  3. **UI Affordance → Runtime Contract**: (a) Mọi slash command có argument autocomplete (`slash_argument_candidates_cached`) phải xử lý tham số khác với bản không tham số; (b) mọi phím tắt quảng cáo trong `--help` / `format_hotkeys` phải có nhánh handler hoạt động; (c) mọi tool hiện `Always allow` trên approval popup phải đi qua được `build_scoped_approval_rule`.
  4. **Production Producer Audit cho Schema Enums [F5]**: Quét source production (loại `#[cfg(test)]` và `tests/`): mọi variant của `SessionEntryKind` và `SlashCommandOutcome` ngoài 2 allowlist khai báo tường minh — `LEGACY_READ_ONLY_VARIANTS` và `PUBLIC_API_EXTENSION_VARIANTS` (gồm 4 public library API variant của `SessionEntryKind`: `Usage`, `Custom`, `CustomMessage`, `Label`) — phải có ít nhất 1 chỗ khởi tạo trong production code, và mọi nhánh match của `SlashCommandOutcome` phải có producer tương ứng.
  5. **Async UI Hot-Path Blocking Guard**: Mở rộng `workspace_guardrails.rs` cấm gọi trực tiếp API sync nặng (`std::fs::read_dir`, `list_sessions(`, `ModelRegistry::load_or_default`, `.finish_prompt(`, `.apply_tree_navigation(`) bên trong `async fn` của `interactive/events/` và `interactive/commands/autocomplete.rs` ngoài `spawn_blocking`.

---

### Wave 1 — P0 Nền tảng, KV Cache & Resource Awareness

*(Lưu ý thực thi: **Track 1B** (`crates/mehh-tools/src/core/shell.rs`) chạy **song song** độc lập 100%; **Track 1A → Track 1C → Track 1D** cùng chạm `settings.rs`, `agent_session/{mod.rs,prompt.rs}`, `interactive/commands/autocomplete.rs` và `interactive/events/{signals.rs,tasks.rs}` nên chạy **tuần tự** hoặc tách worktree riêng rồi merge lần lượt.)*

#### Track 1A — OPT-05: TUI Autocomplete Cache & Async History I/O
- **`crates/mehh-coding-agent/src/interactive/state.rs` & `render.rs`**:
  - Thêm `cached_model_items: Option<(Instant, Vec<SelectItem>)>` và `cached_resume_items: Option<(Instant, PathBuf, Vec<SelectItem>)>` + `invalidate_autocomplete_caches()`.
  - Kế thừa `TranscriptLog` (`Deref<Target = [TranscriptItem]>` + `Index<usize>`) và 187 call site `push_item` đã hoàn tất ở Wave 0 Track 0C.
- **7 file trong `crates/mehh-coding-agent/src/interactive/{commands,events}/`**:
  - Gọi `state.invalidate_autocomplete_caches()` tại **đầy đủ**: `/resume`, `/new`, `/reload`, `/model`, `/connect`, `/fork`, `/clone`, `/import`, `/name` (`commands/mod.rs:1337,1372,1585,1841`), **và trong `reset_transcript_metadata()`, `apply_interactive_resolved_model`, `refresh_connected_state`** (phủ luôn `SelectorKind::Resume/Model/Tree`, `ModelsDiscovered`, và `Alt+M`).
- **`crates/mehh-coding-agent/src/interactive/events/input.rs` & `events/mod.rs`**:
  - Resolve `prompt_history_path()` **đồng bộ trước khi spawn** và tách `load_prompt_history_from(path: &Path)` để task `spawn_blocking` (tuần tự hóa bởi `OnceLock<Mutex<()>>`) không bao giờ race với `HomeEnvGuard` trong test.
  - Giữ `append_prompt_history` sync cho unit test (`tests.rs:11395`), và thêm `append_prompt_history_background` cho call site TUI tại `events/mod.rs:1960`.
- **`crates/mehh-coding-agent/src/interactive/commands/autocomplete.rs`**:
  - Cache TTL 5 giây trong `AutocompleteCaches` cho `/model` (`ModelRegistry::load_or_default`) và `/resume` (`list_sessions`).

#### Track 1B — OPT-04: Semantic Shell Output Compressor + Streaming Priority Capture
- **`crates/mehh-tools/src/core/shell.rs`**:
  - Mở rộng `HeadTailCapture` với `priority_lines: Vec<u8>` (tối đa `32 KiB`), `cur_line_buf` (cap `2 KiB`/dòng), `priority_followup_remaining: u8`.
  - Gọi `clean_terminal_output` trên từng dòng hoàn chỉnh trong `HeadTailCapture::extend` **trước khi** kiểm tra marker lỗi (`error[`, `error:`, `--> `, `panicked at`, `FAILED`, `test result:`, `failures:`, `Traceback`, `AssertionError`, `SyntaxError`, `TypeError`, `FAIL `, `ERR!`, `fatal:`) để không bỏ sót lỗi có mã màu ANSI của `rustc`/`pytest`.
  - Thêm `pub(crate) fn compress_shell_output_semantic(cleaned: &str, max_chars: usize) -> String`:
    - Pass 1: Gộp chuỗi `>= 5` dòng build noise liên tiếp (`Compiling `, `Downloading `, `Fetching `, `Checking `, `Fresh `, `Updating `).
    - Pass 2: Ngân sách 15% head + 60% priority windows (±3 dòng, mỗi dòng cắt tối đa 2.000 chars dùng `crate::core::output::floor_char_boundary` — không dùng `str::floor_char_boundary` để giữ MSRV) + 25% tail.
    - Khi không có marker lỗi nào, giữ nguyên chuỗi `[truncated {expected_omitted} bytes of middle output]` để test `head_tail_capture_reports_exact_omitted_bytes` (`shell.rs:1398`) không gãy.
  - Toàn bộ nén chạy trước `mehh_sandbox::redact_secrets`, và trả thêm metadata `(rawBytes, sentBytes)` qua `AgentToolResult.details["contextSavings"]` phục vụ telemetry OPT-16.

#### Track 1C — OPT-01: Cache-Invariant Deferred Tool Dispatch & Sticky Lead/Worker
- **`crates/mehh-coding-agent/src/tool_search.rs`**:
  - Thêm `ToolSearchTool::new_cache_invariant(catalog)`: không push vào `active_tools`/`dynamic_tools`; trả `name`, `description`, `parameters` ngay trong `ToolResult`.
  - Thêm `pub struct DeferredCallTool { catalog: Arc<DeferredToolCatalog> }` (`name = "call_deferred_tool"`, `Sequential`, `is_read_only() = None`) và `unwrap_deferred_call_target(catalog, args)`.
- **`crates/mehh-coding-agent/src/agent_session/prompt.rs` & `audit.rs`**:
  - Unwrap `call_deferred_tool` trong `config.before_tool_call` bằng `unwrap_deferred_call_target`:
    1. Gọi `mehh_agent::types::strip_inspected_target_args` lên `inner_args` ở **cả** `unwrap_deferred_call_target` lẫn `DeferredCallTool::execute` trước khi forward outer-bound `__mehh_inspected_target*` (chặn spoofing target lồng bên trong).
    2. Validate `inner_args` theo `inner.parameters()` bằng `mehh_ai::validation::validate_tool_arguments`.
    3. Fail-closed (`block: true`) ngay tại `before_tool_call` nếu unwrap hoặc schema validation lỗi.
    4. Dùng tên & args của `inner` cho `ToolInspectionContext` (`origin = Some("deferred_call".into())`), `record_blocked_tool_call`, và unwrap lại `call_deferred_tool` trong **`after_tool_call` trước `apply_after_tool_security`** để `audit.jsonl` ghi đúng tên tool MCP đích.
- **`crates/mehh-coding-agent/src/agent_session/tools.rs`, `subagent/mod.rs`, `anti_drift_guardrails.rs`**:
  - Trong `AgentSession::enable_deferred_mcp_tools`: giữ `self.dynamic_tools` rỗng và **đăng ký/re-attach đủ cả `tool_search` lẫn `call_deferred_tool` ở CẢ 2 nhánh** (`if let Some(ref catalog)` chạy sau `/mcp reconnect` VÀ nhánh `else` khởi tạo lần đầu).
  - Lọc `call_deferred_tool` đồng bộ với `tool_search` ở `strip_mcp_tools`, `clear_deferred_mcp_tools`, `codemode_backing_tools`, `build_subagent_tool`, `filter_tools_for_mode`, và `anti_drift_guardrails.rs`.
- **`crates/mehh-coding-agent/src/lead_worker.rs`, `settings.rs`, `agent_session/mod.rs`**:
  - Thêm `Settings::sticky_lead_worker: Option<bool>` (mặc định `true`, exhaustive trong `SettingsManager::merge`, hỗ trợ `/settings`).
  - Giữ `LeadWorkerManager::new` khởi tạo `sticky: false` (không phá test rescue-window hiện có tại `lead_worker.rs:248` & `subagent/tests.rs`), và gán `lw.sticky = settings.sticky_lead_worker.unwrap_or(true)` trong `AgentSession::new_with_options` / `reload()`.
  - Khi `sticky == true`: chuyển Lead → Worker tối đa 1 lần ở `lead_turns`, và khi Worker escalate thì khóa `locked_to_lead = true` tới hết prompt.

#### Track 1D — OPT-11 + OPT-13 (mở rộng) + `harness_profile` + Timeout Hint
- **`crates/mehh-coding-agent/src/settings.rs` & `interactive/commands/{settings_ui.rs,autocomplete.rs}` [F5]**:
  - Thêm `pub enum HarnessProfile { Auto, Minimal, Guided }` (`harness_profile: Option<HarnessProfile>`), `pub auxiliary_model: Option<String>`, cập nhật `SettingsManager::merge`.
  - Vì `SettingsList` chỉ hỗ trợ cycle danh sách giá trị rời rạc (không có ô nhập text tự do): ở Wave 1 chỉ nối 3 key đã khai báo trong Wave 1 — đưa `harness_profile` và `sticky_lead_worker` vào `SettingsList`, còn `auxiliary_model` hỗ trợ qua `/settings auxiliary_model <model|none>` (`apply_setting_value` + `autocomplete.rs`); **bắt buộc cập nhật `copy_toggle` (`settings_ui.rs:7`, có `debug_assert!(false, "unhandled copy_toggle key")`) cho đủ 3 key của Wave 1** (`harness_profile`, `auxiliary_model`, `sticky_lead_worker`). Phần UI/`SettingsList`/`copy_toggle`/autocomplete cho `auto_verify` nối cùng lúc với việc khai báo `Settings::auto_verify` tại Wave 3 Track 3B để tránh lỗi biên dịch sau Wave 1.
- **`crates/mehh-coding-agent/src/agent_session/{compaction.rs,mod.rs}` & `interactive/events/tasks.rs`**:
  - Mở rộng `AgentSession::summarization_target` và `SummarizationTargetSnapshot::resolve` theo chuỗi `settings.auxiliary_model -> lead_worker.worker_model -> self.model` (giữ rule cô lập credential theo provider `is_same_provider`); trong `reload()` cũng load `ModelRegistry` khi `settings.auxiliary_model.is_some()`.
- **`crates/mehh-coding-agent/src/agent_session/prompt.rs` & `interactive/events/signals.rs` (OPT-11)**:
  - Tiêm 1 dòng `[meter: turn X/Y | ctx P% (Uk/Wk) | elapsed Ts | $C]` đúng **1 lần/turn** trong `config.prepare_request` (khóa theo `last_metered_tool_call_id`, qua `tail_replacement`, 0% cache bust).
  - Chèn dòng `[meter: ...]` **trước** bất kỳ trailing `<working_checklist>...</working_checklist>` nào (`trailing_generated_moim_spans`) để không làm hỏng nhận diện MOIM; và trong `interactive/events/signals.rs:517::extract_tool_error_preview_and_hint`, **bỏ qua các dòng bắt đầu bằng `[meter: `** để không lọt vào preview lỗi khi mở lại session.
- **`crates/mehh-coding-agent/src/system_prompt.rs`**:
  - Ghi rõ shell tool hỗ trợ tham số `timeout` lên tới `600_000`ms (10 phút) để tránh vòng lặp polling.
  - Điều chỉnh độ gọn của `<rules>` theo `harness_profile`.

---

### Wave 2 — P0 Context & Edit Quality (2 track song song)

#### Track 2A — OPT-03: Hash-Anchored `ReadTool` (mặc định), 3-Tier `EditTool` & `ApplyPatchTool` Anchor Guard
- **`crates/mehh-tools/src/core/text.rs`**:
  - Thêm `line_hash_tag(line: &str) -> [u8; 2]` (FNV-1a 32-bit → 2 ký tự base36 `[0-9a-z]`, bỏ qua trailing `' '`/`'\t'`/`'\r'`).
  - `StreamingLineHasher` dùng run-length encoding `pending_ws: Vec<(u8, usize)>` cho trailing `' '`/`'\t'`/`'\r'` qua ranh giới chunk 64 KiB, chỉ flush vào FNV-1a khi gặp byte non-ws tiếp theo và bỏ qua ở `finish_line()`.
  - Thêm `parse_line_anchor`, guard `pub(crate) fn looks_like_echoed_anchors(text: &str, original_file: &str) -> bool`, và nâng cấp `closest_line_hint` trả cửa sổ **±3 dòng** dạng `{line}#{tag}|...`.
  - Giữ dùng `crate::core::text::split_bom` (không dùng `strip_prefix('\u{feff}')` bị cấm bởi `workspace_guardrails.rs:1917`).
- **`crates/mehh-tools/src/read.rs` & `crates/mehh-tools/src/lib.rs`**:
  - Bật mặc định `{line_no}#{tag}|{line}` ở mọi `harness_profile`, thêm tham số `raw: bool` (mặc định `false`). Nạp mọi fragment vào `StreamingLineHasher` **trước** `if self.cur_truncated { return; }`.
  - Cập nhật test assertions `ReadTool` ở cả `read.rs` lẫn `mehh-tools/src/lib.rs:368,388` (và kiểm tra `lib.rs:818`), bổ sung test `raw: true` và test dòng `> 2000` chars cắt ngang chunk 64 KiB.
- **`crates/mehh-tools/src/edit.rs`**:
  - Nới `edits.items.required` từ `["oldText", "newText"]` thành `["newText"]` và khai báo `startAnchor`, `endAnchor` ở cả top-level và `edits.items.properties`.
  - Thực thi: Guard `looks_like_echoed_anchors` → Tầng 0 `AnchoredRange` (fail-closed kèm cửa sổ ±3 dòng) → Tầng 1–2 Exact & trailing-ws → Tầng 3 Uniform-Indent Unique Match (multi-line `>= 2` dòng không rỗng, từ chối trộn tab/space, áp lại `delta_indent`, giữ BOM/CRLF).
- **`crates/mehh-tools/src/apply_patch/tool.rs`**:
  - Thêm guard `looks_like_echoed_anchors` cho các dòng `+`/`-` trong hunk `Add File` / `Update File` của `ApplyPatchTool`: trả lỗi rõ ràng nếu model chép nhầm prefix `^\d+#[0-9a-z]{2}\|` từ `ReadTool` vào patch trong khi file gốc không mang định dạng đó.

#### Track 2B — OPT-02 + OPT-12: Lai Model Tự Dọn (`context_prune`) & Harness Epoch Masking
- **`crates/mehh-coding-agent/src/context_prune.rs` [NEW] + `tool_inspection.rs` + `agent_session/{mod.rs,prompt.rs}` + `interactive/events/signals.rs`**:
  - Tạo `ContextPruneTool` (`name = "context_prune"`, `Sequential`) với 2 action `inspect` và `prune(targets: [{ tool_call_id, summary }])`.
  - **Auto-Approve an toàn**: `ContextPruneTool` khai báo `is_read_only() -> Some(false)` và override **`is_safe_for_auto_approve(&self, _) -> Some(true)`** (cùng cho phép trong `PermissionInspector::is_exploration_only` bên cạnh `tool_search`) để không bị chặn ở `Chat` mode và không bật popup duyệt ở `SmartApprove` (vẫn bị `NeverAllow` chặn nếu user cấu hình).
  - **`ContextPruneState` (`Arc<Mutex<...>>`) giữ 3 thành phần**:
    1. `live_tool_results: Vec<PrunableToolResultSummary>` (`tool_call_id`, `tool_name`, `size_chars`, `first_line_preview`) được `prepare_request` / `after_tool_call` cập nhật từ `req_ctx.context.messages` để `inspect` nhìn thấy ngay các `ToolResult` vừa sinh trong chính vòng `run_agent_loop` đang chạy.
    2. `pending_in_memory`: áp dụng ngay lên `req_ctx.context.messages` trong `prepare_request` (bảo toàn `Image` blocks & `<working_checklist>`), **compose trực tiếp MOIM + `[meter: ...]` lên `ctx.messages.last_mut()`** trong cùng nhánh `update.context` (không để `if/else if` của `agent_loop.rs:292-323` làm rớt `tail_replacement`).
    3. `pending_to_persist`: ghi batched `SessionEntryKind::ContextEdit` trong helper chung gọi bởi **cả `finish_prompt` (nếu giữ test sync) lẫn `finish_prompt_async` (TUI `signals.rs:724`, Print/RPC & overflow retry)**, map `tool_call_id -> entry.id` trên cả entries cũ lẫn entries vừa append từ `new_messages`; **ngay khi commit xong `pending_to_persist` (kể cả Case B mid-turn overflow `finish_prompt_async(prefix)`), clear luôn `pending_in_memory`** để continuation turn không áp lại lần 2; và clear cả 2 queue khi Case A overflow retry / abort.
  - **Session Switch Cleanup**: Trong `AgentSession::on_session_switched()` (`agent_session/mod.rs:1273`), xóa sạch `ContextPruneState` (`live_tool_results`, `pending_in_memory`, `pending_to_persist`) để tránh rò rỉ chéo session.
  - Đồng bộ đủ 6 điểm nối dây: `.agents/wiring_manifest.json`, `bootstrap.rs`/`main.rs`, `format_tool_args_summary`, `summarize_tool_args_with_count`, loại khỏi `codemode_backing_tools`, `build_subagent_tool`, `filter_tools_for_mode`.
- **`crates/mehh-coding-agent/src/compaction.rs` & `agent_session/compaction.rs`**:
  - Thêm `plan_epoch_observation_masking` (Stale-Read Coalescing khi mutation `!tr.is_error` + Bulky Output Masking `>= 1_500` chars ngoài 4 assistant turns gần nhất, gate tiết kiệm `>= 4_000` tokens, giữ `Image` và `<working_checklist>`).
  - Nâng cấp `prune_oversized_old_tool_results_async` kích hoạt ở ngưỡng thích ứng **75%** (`auto`/`minimal`) hoặc **68%** (`guided`), ghi nhận `raw_bytes_produced` / `bytes_sent_to_context` cho telemetry `/session`.

---

### Wave 3 — P1 Tìm kiếm, Intent WebFetch, Adaptive Auto-Verify, Subagent & Bộ nhớ Xuyên phiên

#### Track 3A — OPT-07 + OPT-16: Shared `WorkspaceFileIndex`, 8 KiB Grep, RepoMap, Intent `web_fetch` & `/session` Savings Telemetry
- **`crates/mehh-tools/src/core/index.rs` [NEW] & `core/mod.rs`**:
  - Shared cache TTL 15s, tối đa 20.000 file, cờ `truncated: bool`, key `(canonical_root, include_protected)`, bỏ `.git`, tôn trọng `is_protected_credential_name`.
  - Gọi `invalidate_workspace_index_for_path` từ **4 nơi**: `WriteTool`, `ApplyPatchTool`, `UndoEditTool`, và `execute_shell_tool` (cho `cwd`). Khi `truncated && target_path != root`, fallback sang `WalkBuilder` mục tiêu.
- **`crates/mehh-tools/src/grep.rs`, `find.rs`, `file_complete.rs`**:
  - `GrepTool`: bỏ extension binary + probe 8 KiB check `0x00` (vẫn quét `0x00` phần còn lại khi đọc tiếp) + prefilter literal (`contains` / `contains_ascii_ci`). `FindTool` & `file_complete.rs` dùng chung `core::index`.
- **`crates/mehh-tools/src/analyze.rs` & `crates/mehh-coding-agent/src/system_prompt.rs`**:
  - Thêm mode `"repo_map"` (`<= 6_000` bytes) + rule nhắc dùng `analyze` trong `system_prompt.rs`.
- **`crates/mehh-tools/src/web/{fetch_tool.rs,output.rs}` (OPT-16 — học `context-mode`)**:
  - Công khai `pub fn spill_dir() -> PathBuf` từ `crates/mehh-tools/src/web/output.rs` làm **single source of truth** dùng chung bên trong `write_spill_file` (`L305`) cho cả Unix (`unix_spill_dir()` tại `L242`) và Windows (`temp_dir().join("mehh-web-fetch")` tại `L368`).
  - Thêm tham số tùy chọn `intent` (alias `query`) vào `WebFetchTool`: khi trang `> 8_000` chars, `format != FetchFormat::Html` (chỉ trích passage từ `Markdown` / `Text`, bỏ qua `Html` thô), và có `intent`, gọi lại `crate::web::native::rank::{tokenize_query_terms, extract_relevant_passages_scored}` (đã bảo toàn code fence qua `split_markdown_blocks`) để trả thẳng ~3–4 KB top passages khớp intent + vẫn luôn ghi file spill đầy đủ (giảm 80–95% token `web_fetch`).
- **`crates/mehh-coding-agent/src/agent_session/{mod.rs,prompt.rs}` & `interactive/commands/mod.rs` (OPT-16 Telemetry)**:
  - Giữ sạch phân tầng crate Layer 2 → Layer 3: Layer 2 (`mehh-tools`: `shell.rs`, `web/fetch_tool.rs`) ghi `(rawBytes, sentBytes)` vào `AgentToolResult.details["contextSavings"]`; Layer 3 (`after_tool_call` trong `prompt.rs`, cùng OPT-02 masking và OPT-12 `context_prune`) cộng dồn vào `ContextSavingsStats { raw_bytes_produced, bytes_sent_to_context }` trên `AgentSession`, reset ở `on_session_switched()`, và hiển thị tỷ lệ tiết kiệm thực tế trong `/session` (`commands/mod.rs:1619`).

#### Track 3B — OPT-06: Adaptive Batch-Aware Post-Edit Auto-Verify (`post_edit_check.rs`)
- **`crates/mehh-tools/src/core/shell.rs`**:
  - Công khai `pub async fn run_program_sandboxed(...)` tách từ `run_shell_with_config` (chạy trực tiếp `(program, args)` qua `mehh_sandbox` + `ProcessTreeGuard`, không qua shell).
- **`crates/mehh-coding-agent/src/post_edit_check.rs` [NEW], `settings.rs`, `interactive/commands/{settings_ui.rs,autocomplete.rs}`, `agent_session/{prompt.rs,tools.rs}`, `subagent/{mod.rs,runner.rs}` [F6]**:
  - Thêm `Settings::auto_verify: Option<bool>` (nối `SettingsManager::merge`, `SettingsList`, `copy_toggle`, `autocomplete.rs`); trong `SettingsManager::try_load_from_paths`, **escalation clamping phải chặn project `.mehh/settings.json` bật `autoVerify: true` cả khi global là `None`** (không chỉ khi `Some(false)`, giống `enforce_web_escalation_guard` tại `settings.rs:802`, vì mặc định ở `auto`/`minimal` Level 1 đang tắt).
  - Thêm struct cấu hình gọn **`AutoVerifyRuntime { trusted, no_approve, harness_profile, auto_verify }`** lên `SubagentTool`, nối tại `build_subagent_tool` (`agent_session/tools.rs`) và sao chép trong `SubagentTool::clone_for_child` (`subagent/mod.rs`).
  - **Level 0** (`<5ms`, mọi mode/untrusted/`ReadOnly`): `serde_json` cho `.json`; cân bằng ngoặc `()[]{}` nhận biết string/raw-string/comment cho `.rs/.ts/.tsx/.js/.jsx/.go/.c/.cpp/.java`.
  - **Level 1** (timeout cứng 4s):
    - Điều kiện chạy: `!after_ctx.is_error`, `trusted && !no_approve`, `sandbox.policy != ReadOnly`, `PermissionMode` là `SmartApprove` hoặc `Auto` (**cấm tuyệt đối ở `Chat` & `Approve`**), không bị `NeverAllow` chặn `cargo`/`python`, bỏ qua khi file sửa là `build.rs`/`Cargo.toml`/`.cargo/*`, mặc định bật ở `guided` và tắt ở `minimal`/`auto` trừ khi `auto_verify == Some(true)`.
    - **Batch-Aware & Offline**: Khi assistant phát nhiều tool `edit`/`write` liên tiếp trong cùng 1 turn, kiểm tra trực tiếp `after_ctx.assistant_message` (đã có sẵn là `pub assistant_message: AssistantMessage` tại `crates/mehh-agent/src/types.rs:173`, không cần sửa `mehh-agent` ở Wave 3) để **chỉ chạy Level 1 trên `apply_patch` hoặc trên file-mutation call cuối cùng của batch** (gom tất cả file đã sửa trong turn, tránh báo lỗi giả giữa chừng và tránh chạy `cargo check` 3–4 lần). Truyền thêm `--offline` cho `cargo check` khi `sandbox.network == NetworkMode::Off`.
    - `.rs`: `cargo check -p <pkg> --message-format=short --quiet [--offline]`.
    - `.py`: `python -I -B -c "import ast, sys; ast.parse(open(sys.argv[1], 'rb').read(), sys.argv[1])" -- <file>` (cô lập `sys.path`, không tạo `.pyc`).
  - Chạy `verify_modified_files` **trước** `apply_after_tool_security` để được redact secrets & audit; nuốt lỗi `sandbox.strict` unavailability trên Windows; trích touched paths cho `apply_patch` từ `result.details`; đảm bảo `subagent/runner.rs:703` vẫn gắn `after_tool_call` khi `auto_verify` bật.

#### Track 3C — OPT-09: Subagent Sanitized Parent Handoff, `files_read` & Batch Cache Alignment
- **`crates/mehh-coding-agent/src/subagent/{mod.rs,runner.rs}`**:
  - Thêm `context_files` (<=8, lọc ngoài `cwd` & `is_protected_resolved_path`) và `handoff` (<=2.000 chars) vào `SubagentTool::parameters_schema()`.
  - Batch `tasks` chia sẻ `batch_cache_id` cho `stream_options.session_id` (tách riêng `agent_id`, manifest, `SubagentControl`); đặt `<parent_handoff>` chung vào cuối `sys` trong `build_child_loop_config`.
  - Bổ sung `files_read: Vec<String>` (qua `collect_read_and_modified_files`) vào `ChildOutcome::metadata_json()`.
  - Đồng bộ `SubagentTool::clone_for_child` & `build_subagent_tool` theo `anti_drift_guardrails.rs`.

#### Track 3D — OPT-14 (`session_search` + Spill BM25) & OPT-15 (`memory_skill` Evidence-Backed)
- **`crates/mehh-coding-agent/src/session_search.rs` [NEW] (OPT-14)**:
  - Tách Okapi BM25 (`k1=1.2, b=0.75`) từ `tool_search.rs::DeferredIndex` thành helper dùng chung.
  - Tool `session_search` (`is_read_only() == Some(true)`) hỗ trợ 4 mode: `search`, `browse`, `read`, và **`search_spill`** (tìm BM25 trực tiếp trên file spill sinh bởi `web_fetch` sau khi xác thực nằm trong `mehh_tools::web::output::spill_dir()` — lưu ý hiện tại chỉ `web_fetch` ghi spill file, không phải `bash`).
  - Resolve `session_id` **chỉ bằng cách khớp trong danh sách direct non-symlink `.jsonl`** của `session_dir_for_cwd(&self.cwd)` (chống `../../agent/auth`); stream-parse trong `spawn_blocking`, giới hạn file/bytes, bỏ qua payload base64 `Image`.
- **`crates/mehh-coding-agent/src/memory_skill.rs` [NEW] (OPT-15 — học `harness2` Evidence-Backed Ledger)**:
  - Tool `memory_skill` (`is_read_only() == Some(false)`) chỉ hỗ trợ:
    - `save_memory(action: "upsert" | "delete", section, content, evidence)`: yêu cầu `evidence` ngắn gọn khi `upsert` (ví dụ lệnh test/check vừa pass xác nhận quy tắc) và hỗ trợ cập nhật/xóa mục cũ theo `section` trên `<cwd>/.mehh/MOIM.md` (cap `MAX_MOIM_BYTES = 8192`; nếu vượt ngưỡng trả `Err` nhắc model dùng `action: "delete"` dọn bớt mục cũ thay vì cắt cụt nội dung).
    - `save_skill(name, description, body, scope)`: slug whitelist `^[a-z0-9][a-z0-9_-]{0,63}$`, từ chối hoặc chuẩn hóa `\r`, `\n`, `---` trong `name`/`description` để không phá `skills.rs::parse_frontmatter` (`L22`), ghi atomic `SKILL.md`.
  - **Hàng rào bảo mật & visibility bắt buộc [F6]**:
    1. Fail-closed khi `!trusted` cho **tất cả scope** (cả repo lẫn global `~/.mehh/agent/skills`).
    2. Tự kiểm tra `SandboxPolicy::ReadOnly` trong `execute()`.
    3. Đổi `skills::is_link_entry` (`skills.rs:96`) từ private sang `pub(crate)`; lưu ý `is_link_entry` trả `true` (fail-closed) khi gặp `NotFound`, nên khi `<cwd>/.mehh/skills/<slug>` chưa tồn tại chỉ gọi `is_link_entry` trên các **ancestor đang tồn tại**, sau khi `create_dir_all` mới kiểm tra canonical containment trước khi ghi.
    4. **Tuyệt đối không đặt tên bất kỳ field nào trong schema của `memory_skill` là `"path"`** (tránh đụng `SecurityInspector` chặn `.mehh` trước khi vào whitelist của `MemorySkillTool`).
    5. Truyền handle từ field có sẵn `AgentSession::moim_file_cache` (`agent_session/mod.rs:232`) để invalidate khi `save_memory`; đặt `skills_dirty: Arc<AtomicBool>` để `finish_prompt_async` reload `self.skills` + rebuild `system_prompt` giữa các prompt (**tôn trọng `self.cli_session_overrides.skip_skills` (`--no-skills`)**), và reset `skills_dirty` trong `on_session_switched()`.
    6. Đồng bộ 6 điểm nối dây (loại khỏi `codemode_backing_tools`, `build_subagent_tool`, `filter_tools_for_mode`, thêm vào `.agents/wiring_manifest.json`, `bootstrap.rs`, `main.rs`, `format_tool_args_summary`, `audit.rs`); giữ nguyên `.mehh` bị chặn cứng ở `write`/`edit`/`apply_patch`/`bash`.

---

### Wave 4 — Core Runtime & Sandbox (`mehh-agent` + `mehh-sandbox`)

#### Track 4A — OPT-08: Speculative Pipelined Read-Only Execution tại `ToolCallEnd`
- **`crates/mehh-agent/src/{types.rs,agent_loop.rs}` & `crates/mehh-coding-agent/src/{tool_inspection.rs,agent_session/prompt.rs}`**:
  - Thêm `fn is_speculatable(&self) -> bool { false }` trên trait `AgentTool` (chỉ trả `true` cho tool đọc local thuần: `read`, `ls`, `find`, `grep`, `analyze`, `session_search`; **loại trừ** `web_search`, `web_fetch` và mọi MCP tool).
  - Thêm `SpeculativeApproval { approved_path, approved_paths }` và `AgentLoopConfig::can_speculate_tool_call`.
  - **Chống đếm đúp `RepetitionInspector`**: Trong `ToolInspectionManager::inspect_speculative`, bắt buộc gọi **`evaluate_sec_and_perm_only`** (`tool_inspection.rs:2688`) kết hợp trực tiếp method chỉ đọc **đã có sẵn `RepetitionInspector::peek_sync_with_discriminator`** (`tool_inspection.rs:2188`, không tạo trùng; tuyệt đối KHÔNG gọi `inspect()` hay `inspect_sync_with_discriminator` có mutate bộ đếm).
  - Tại `ToolCallEnd`: chỉ speculate tối đa 4 task đồng thời khi `arguments_error.is_none()`, `!seen_sequential_barrier`, `is_speculatable() == true`, `is_safe_for_auto_approve == Some(true)`, đã strip & validate args; chạy với `on_update = None` và `spec_cancel = cancel.child_token()`.
  - Khi stream `Done` với `StopReason::ToolUse`: đối chiếu lại `(id, name, arguments)`, chạy `before_tool_call` (tăng bộ đếm `RepetitionInspector` **đúng 1 lần duy nhất** & kiểm tra policy) trước khi tiêu thụ kết quả speculative (nếu bị chặn thì hủy bỏ kết quả và ghi audit block); phát `ToolExecutionStart` → `ToolExecutionEnd` → `MessageStart`/`MessageEnd` đúng thứ tự chuẩn.

#### Track 4B — OPT-10: Session-Scoped `SandboxNetworkProxy` Pool & Fast Windows Shell Dispatch
- **`crates/mehh-sandbox/src/net_proxy.rs` & `crates/mehh-tools/src/{core/shell.rs,bash.rs,lib.rs}`**:
  - Thêm monotonic `seq` + `blocked_cursor()` / `blocked_attempts_since(cursor)` + `ProxyPolicyKey` (gồm cả transport/backend `LinuxUdsBridge` vs `LoopbackTcp`, `allowed_connect_ports`, `allow_private_ips`, `max_concurrent_conns`).
  - Tạo **`Arc<ProxyPool>` sở hữu bởi `AgentSession`** truyền qua `ToolRuntimeOptions` (exhaustive, không `..Default::default()`), tự `shutdown()` trong `Drop`, check `!accept_task.is_finished()`, fallback proxy ephemeral riêng nếu proxy pool đang bị lệnh khác mượn song song.
- **Windows Direct Exec Fast-Path (`crates/mehh-tools/src/core/shell.rs` + `crates/mehh-sandbox/src/backend/windows.rs`)**:
  - Cache đường dẫn `powershell.exe` bằng `OnceLock`.
  - Chỉ direct-exec qua `run_shell_windows_sandboxed` khi:
    1. Lệnh không chứa bất kỳ metacharacter / quote / biến môi trường nào (`'`, `"`, `` ` ``, `$`, `%`, `~`, `*`, `?`, `[`, `]`, `=`, `|`, `&`, `;`, `>`, `<`, `(`, `)`, `\n`).
    2. Binary nằm trong allowlist và được **resolve thành đường dẫn `.exe` tuyệt đối trên `PATH` (loại trừ `.` và canonical `cwd`)** — triệt tiêu 100% CWD binary hijacking.
    3. Không direct-exec `.cmd`/`.bat`/`.ps1` (bỏ `npm` khỏi fast-path hoặc fallback PowerShell nếu không phải `.exe`); đặt `PYTHONUTF8=1` cho `python`/`pytest`.

---

## 4. Lộ trình Kiểm thử Bắt buộc (Windows PowerShell 5.1)

Sau mỗi Wave chạy bộ test mục tiêu của Wave đó + 3 suite guardrail:
- **Wave 0**:
  `cargo test -p mehh-tui --lib`
  `cargo test -p mehh-cli --lib`
  `cargo test -p mehh-tools --lib web::`
  `cargo test -p mehh-coding-agent --lib trust::`
  `cargo test -p mehh-coding-agent --lib models_config::`
  `cargo test -p mehh-coding-agent --lib rpc::`
  `cargo test -p mehh-coding-agent --lib interactive::`
  `cargo test -p mehh-cli --test workspace_guardrails`
  `cargo test -p mehh-cli --test anti_drift_guardrails`
  `cargo test -p mehh-cli --test wiring_contracts`
- **Wave 1**:
  `cargo test -p mehh-tools --lib core::shell::`
  `cargo test -p mehh-coding-agent --lib tool_search::`
  `cargo test -p mehh-coding-agent --lib lead_worker::`
  `cargo test -p mehh-coding-agent --lib agent_session::`
  `cargo test -p mehh-coding-agent --lib interactive::`
- **Wave 2**:
  `cargo test -p mehh-tools --lib core::text::`
  `cargo test -p mehh-tools --lib read::`
  `cargo test -p mehh-tools --lib edit::`
  `cargo test -p mehh-tools --lib apply_patch::`
  `cargo test -p mehh-tools --lib`
  `cargo test -p mehh-coding-agent --lib context_prune::`
  `cargo test -p mehh-coding-agent --lib compaction::`
  `cargo test -p mehh-coding-agent --lib session::`
- **Wave 3**:
  `cargo test -p mehh-tools --lib core::index::`
  `cargo test -p mehh-tools --lib grep::`
  `cargo test -p mehh-tools --lib find::`
  `cargo test -p mehh-tools --lib analyze::`
  `cargo test -p mehh-tools --lib web::`
  `cargo test -p mehh-coding-agent --lib file_complete::`
  `cargo test -p mehh-coding-agent --lib post_edit_check::`
  `cargo test -p mehh-coding-agent --lib settings::`
  `cargo test -p mehh-coding-agent --lib subagent::`
  `cargo test -p mehh-coding-agent --lib session_search::`
  `cargo test -p mehh-coding-agent --lib memory_skill::`
- **Wave 4 & Chốt hạ toàn diện**:
  `cargo test -p mehh-agent --lib`
  `cargo test -p mehh-sandbox --lib`
  `cargo test -p mehh-tools --lib bash::`
  `cargo check -p mehh-cli --lib --bin mehh`
  `cargo test -p mehh-cli --test workspace_guardrails`
  `cargo test -p mehh-cli --test anti_drift_guardrails`
  `cargo test -p mehh-cli --test wiring_contracts`
  `cargo clippy --no-deps -p mehh-agent -p mehh-sandbox -p mehh-tools -p mehh-coding-agent`

---

## 5. Đánh giá Định lượng Ngoại tuyến A/B (Học mô hình `harness2`)

Sau khi hoàn tất Wave 1–4, dùng chính `mehh --mode json -p ...` (headless) chạy cùng một tập **10–15 task thực tế** trên 3 cấu hình (`harness_profile = minimal` vs `guided` vs `auto`, và bật/tắt `OPT-03` / `OPT-06`) để đo bằng số liệu thật (không tối ưu bằng cảm tính):
- Tỷ lệ pass ngay lượt đầu (1st-pass) & tỷ lệ hoàn thành cuối cùng.
- Tổng input/output tokens, **Prompt Cache Hit %**, và tỷ lệ tiết kiệm byte trên `/session`.
- Tổng thời gian wall-clock & TTFT trung bình mỗi turn.
