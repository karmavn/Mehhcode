# Thiết Kế Nâng Cấp & Tối Ưu Toàn Diện Mehhcode (12 Crates)

- **Ngày:** 2026-12-27
- **Commit nền (đã push `origin/main`):** `beeb728` (`chore: snapshot crate split, cleanup, and audit remediation state`)
- **Trạng thái:** Đã hoàn tất đặc tả (chờ người dùng duyệt bản cuối để chuyển sang `writing-plans`)
- **Liên kết tài liệu:** Mở rộng và bổ trợ cho [2026-12-27-audit-remediation-design.md](2026-12-27-audit-remediation-design.md) (SP1–SP6) — không lặp lại hoặc mâu thuẫn các hạng mục SP1–SP6 đã định nghĩa.

---

## 1. Mục đích & Lý do (Intent & Why)

Mehhcode là coding agent CLI/TUI gồm 12 crates viết bằng Rust stable trên `tokio`. Đợt kiểm toán toàn diện 6 trục tại commit `beeb728` phát hiện nhiều điểm nghẽn có tác động dây chuyền giữa hiệu năng, chi phí token, độ mượt TUI, độ tin cậy end-to-end và độ chính xác bảo mật (ví dụ: `ProxyPool` đạt `0%` hit rate do closure `ip_validator`, walk `.env` vô ích trên Windows, race condition giữa hai `subagent(mode="coding")` song song, parent `AgentSession` không cứu chuyển khi dính `429`/`529` kéo dài, `MouseEventKind::Moved` phá vỡ bộ điều tiết khung hình TUI, và `1,660,938 B` dữ liệu `.rodata` chết trong `mehh-search`).

Bản spec này gom các hạng mục thành một kiến trúc thống nhất theo nguyên tắc **đo đạc trước (instrumentation-first) -> vá lỗi rủi ro thấp tác động cao -> tối ưu hệ thống sâu -> mở rộng tính năng ROI cao**, đảm bảo mọi cải thiện đều chứng minh bằng số đo thực tế trước/sau mà không phá vỡ các invariant an toàn và tối giản của codebase.

### Phân tách phạm vi với `2026-12-27-audit-remediation-design.md`

- Các hạng mục đã thuộc SP1–SP6 của [2026-12-27-audit-remediation-design.md](2026-12-27-audit-remediation-design.md) giữ nguyên ở spec đó. Lưu ý tại commit `beeb728`, một phần SP2/SP3 đã hạ cánh (ví dụ `hash_json_canonical_at_depth` tại `tool_inspection.rs:2145`, `connect_with_configs` truyền `trusted=false` tại `mcp_manager.rs:296`).
- Spec này nhắm trực tiếp vào nền `beeb728` và sở hữu **13 PR tối ưu hóa & nâng cấp năng lực (PR-01 → PR-13)** phủ 6 trục vận hành; khi implement PR-02/PR-03/PR-08, bỏ qua bất kỳ tiểu mục SP1–SP6 nào đã hoàn tất trên `HEAD` thay vì làm lại.

---

## 2. Bằng chứng đã xác minh (Verified Evidence)

### 2.1. Số đo baseline thực tế (chụp tại `68c4796` trước `beeb728`)

- **Môi trường:** `Microsoft Windows NT 10.0.19045.0` (2 vCPUs), `rustc 1.100.0`, `cargo 1.100.0`.
- **Binary hiện có trên đĩa:** `target/debug/mehh.exe` = **`101,374,464 bytes` (`96.68 MiB`, profile `dev`, `line-tables-only`)**.
- **Kết quả đo 5 lượt/cấu hình:**

| Phép đo | Median | Min–Max | Diễn giải từ mã nguồn |
|---|---:|---:|---|
| `mehh.exe --version` | `153.0 ms` | `132.9–3221.1 ms` | Thoát ngay trong `CliArgs::parse()` (`crates/mehh-cli/src/main.rs:628`) |
| `mehh.exe --help` | `559.2 ms` | `132.7–1335.0 ms` | Không chạm FS/Tokio |
| `-p --provider faux --no-session --no-mcp --no-skills --no-prompt-templates --no-context-files "ping"` (EOF stdin) | `173.0 ms` (`bench.wall_ms = 52 ms`) | `122.0–194.7 ms` | `121 ms` tiền-bootstrap bị mù vì `bench_started_at` chụp sau `AgentSession::new_with_options` (`crates/mehh-cli/src/bootstrap.rs:470-475`) |
| `-p --provider faux --no-session --no-mcp "ping"` (EOF stdin, mặc định bật skills/templates/context) | `312.8 ms` (`bench.wall_ms = 72 ms`) | `236.1–467.7 ms` | `+139.8 ms` từ eager skills/templates/context scan; `240.8 ms` bị mù trong `wall_ms` |
| `-p --provider faux --models faux-1 --no-session --no-mcp "ping"` (EOF stdin, tắt `is_faux_fast`) | `459.9 ms` (`bench.wall_ms = 197 ms`) | `395.3–684.9 ms` | `+147.1 ms` thêm cho `ModelRegistry::load_with_discovered_or_default` trước Tokio (`crates/mehh-cli/src/main.rs:670-688`) |
| `-p --provider faux --no-session --no-mcp "ping"` (open non-TTY stdin pipe chưa EOF) | `912.2 ms` (`bench.wall_ms = 608 ms`) | `832.1–1710.6 ms` | `+536 ms` do `read_piped_stdin_for_prompt` chờ `FIRST_READ_IDLE_WINDOW` (`crates/mehh-cli/src/lib.rs:704-718`) |
| `--mode json --provider faux --no-session --no-mcp "ping"` (open non-TTY pipe) | `953.0 ms` (`bench.wall_ms = 662 ms`) | `873.3–1588.5 ms` | Đường init giống `-p` |
| `peak_rss_mb` trên Windows | `null` | `null` | `linux_peak_rss_mb()` trả cứng `None` ngoài Linux (`crates/mehh-cli/src/bench_summary.rs:18-34`) |
| Tài nguyên `.rodata` trong `mehh-search` | `o200k_base.tkv.zst` = `814,833 B`; `external_bangs.tsv` = `846,105 B`; `cl100k_base.tkv.zst` = `372,950 B` | cố định | Tổng chết trong bản nhúng: `1,660,938 B` (`~1.58 MiB`) |
| Release binary size, live `ttft_ms`, `sandbox_spawn_ms`, `speculative_hit_rate`, TUI `frame_render_p95_us` | `not measured` | — | Phải chụp mốc chính thức sau PR-01 (không build `--release` trong lượt audit theo `AGENTS.md`) |

> **Lưu ý:** Sau khi `beeb728` được commit, các số đo baseline chính thức trước khi sửa PR-02 phải được chụp lại trên đúng commit `beeb728` (hoặc commit PR-01) bằng bộ lệnh chuẩn ở Mục 6.1.

### 2.2. Bản đồ bằng chứng mã nguồn (`file:line` đã đối chiếu tại `beeb728`)

- **Guardrails & DAG:**
  - `allowed_crate_layers()` (`crates/mehh-cli/tests/workspace_guardrails.rs:278-333`): `mehh-cli` không phụ thuộc trực tiếp `mehh-sandbox`; `mehh-coding-agent` đã phụ thuộc `mehh-sandbox` và re-export helper OS (`crates/mehh-coding-agent/src/lib.rs:43-49`).
  - `ALLOWED_UNSAFE_FFI_PREFIX = "crates/mehh-sandbox/"`, `ALLOWED_UNSAFE_FFI_FILES = &["crates/mehh-coding-agent/src/settings.rs"]` (`workspace_guardrails.rs:703-704`). Mọi `unsafe` production phải có `// SAFETY:` trong 3 dòng trước.
  - `ALLOWED_HTTP_CLIENT_CONSTRUCTOR_FILES = &["crates/mehh-ai/src/http_safety.rs"]` (`workspace_guardrails.rs:359`).
  - `tools/bench/harbor_agent.py:207-232`: `validate_sidecar` khóa cứng `schema_version == 1`, `incomplete_calls == 0`, `usage` map, và `peak_rss_mb` (null hoặc số thực không âm).
- **Trục 1 (Cold-start, Binary & RAM):**
  - `crates/mehh-cli/src/main.rs:606-714`: `ModelRegistry::load_with_discovered_or_default` chạy đồng bộ trước Tokio multi-thread; `bootstrap.rs:470-475` bật `bench_started_at` muộn.
  - `crates/mehh-coding-agent/src/agent_session/mod.rs:1065-1204`: eager skills/templates/permissions/`SecurityAuditLog::new`/`SessionSpillRegistry`; `auxiliary_model` reload `ModelRegistry` lần 2 (`mod.rs:1126-1148`); `cwd.canonicalize()` lặp ≥4 lần (`trust.rs`, `storage.rs`, `session_spill.rs`, `system_prompt.rs`).
  - `crates/mehh-search/Cargo.toml:14,20`: kéo thêm `rustls-tls-native-roots`, `brotli`, `vocab-o200k_base` (không dùng). `crates/mehh-search/src/external_bangs.rs:14` nhúng `external_bangs.tsv` (`846,105 B`); được gọi tại `aggregator.rs:575` và `query.rs:182,187`, nhưng `crates/mehh-tools/src/web/backend.rs:115-122` trả `Err("mehhsearch attempted no engines")` khi bang redirect không chạy engine nào.
  - `crates/mehh-search/src/budget.rs:31-45`: đã có sẵn `pub fn count_tokens(text: &str, tokenizer: Tokenizer) -> usize` dùng `tiktoken 4.1.2` + `vocab-cl100k_base`.
  - Root `Cargo.toml:44`: `windows-sys 0.61.2` chưa bật `Win32_System_ProcessStatus`, nhưng `mehh-sandbox` khai báo `#[link(name = "kernel32")] extern "system"` trực tiếp mà không phụ thuộc `windows-sys` hay `libc`.
- **Trục 2 (Token, Prompt Cache & Cost):**
  - `crates/mehh-coding-agent/src/compaction.rs:603-605`: `estimate_chars_tokens(chars) = chars.div_ceil(4)`; `compaction/tests.rs:253` khóa cứng test `"é".repeat(400) == 100`.
  - `crates/mehh-coding-agent/src/compaction.rs:126-177` & `session/projection.rs:514-565`: sau `ContextEdit`, bỏ provider anchor hoàn toàn. `compaction.rs:1578`: `EPOCH_MASK_MIN_SAVINGS_TOKENS = 4_000` không tính chi phí cache-write `1.25×–2.0×`.
  - `crates/mehh-coding-agent/src/agent_session/prompt.rs:1969` chạy `run_proactive_compaction_inner(false)` **trước** `on_new_external_user_prompt(&pre_cancel)` ở `prompt.rs:1977` (reset `lead_worker`).
  - `crates/mehh-coding-agent/src/agent_session/prompt.rs:1625,1673`: `strip_recent_files_from_messages` xóa `<recent_files>` lúc persist -> phá cache ở prompt tiếp theo.
  - `crates/mehh-coding-agent/src/lead_worker.rs:228-235`: `reset_for_new_prompt` gây ping-pong Lead↔Worker ở mỗi ranh giới prompt mới.
  - `crates/mehh-coding-agent/src/agent_session/mod.rs:627-629` & `tools.rs:120-122`: `DEFERRED_MCP_TOOL_COUNT_THRESHOLD = 10`, `DEFERRED_MCP_TOOL_TOKEN_THRESHOLD = 10_000` -> tối đa 9 MCP tools vẫn rò vào eager pool dưới `Core4WithDeferred`.
  - **Ràng buộc tương thích `EditTool` đã xác minh:** `crates/mehh-tools/src/edit.rs:614` tài liệu hóa và hỗ trợ `startAnchor`/`endAnchor` dựa trên prefix `N#xx|` của `ReadTool`; `crates/mehh-tools/src/core/text.rs:154-190` kiểm tra `looks_like_echoed_anchors`. **Do đó không được âm thầm bỏ `N#xx|` mặc định mà không đổi đồng bộ prompt + hợp đồng `EditTool`.**
  - Tool caps hiện hữu: `read`/`grep`/`find`/`ls` `100 KiB` không spill; `edit`/`apply_patch`/`undo_edit` echo tối đa `64 KiB` unified diff vào `content`; `html_markdown.rs` không skip `<nav>`/`<header>`/`<footer>`/`<aside>`; `core/shell.rs` mặc định `compact: false`; `mehh-mcp/src/tool_adapter.rs` cho phép schema tới `64 KiB`/tool và description `4 KiB`.
- **Trục 3 (Agent Loop, Tool I/O & Sandbox):**
  - `crates/mehh-sandbox/src/net_proxy.rs:781-791` & `crates/mehh-tools/src/core/shell.rs:2078-2088`: `shell.rs:2083` luôn set `ip_validator: Some(...)`, khiến `ProxyPool::acquire` bỏ qua pool 100%. `stop_inner` (`net_proxy.rs:654-666`) chạy blocking `remove_dir_all` trên Tokio drop.
  - `crates/mehh-sandbox/src/prepare.rs:229-265,310-460,658-878`: walk tối đa 2,048 dirs tìm `.env` + `symlink_metadata`/`canonicalize` mỗi lần spawn; `backend/windows.rs:1897-2055` không hề đọc `protected_paths`/`deny_read_paths`, tạo mới Restricted Token mỗi lần và luôn build `diagnostic_context` kể cả khi thành công.
  - `crates/mehh-tools/src/core/shell.rs`: thiếu hoàn toàn bảng `NON_INTERACTIVE_ENV`.
  - `crates/mehh-agent/src/agent_loop.rs:1032-1038` & `crates/mehh-coding-agent/src/subagent/runner.rs:1199`: `can_speculate_tool_call` là `None` trên subagent nên `SpeculativePool` chết 100%. `cached_tool_defs` không được populate; `validate_tool_arguments` chạy 3–4×/tool; `stream_assistant_response:1217` clone `partial` dù `on_event` là `None`; `subagent/runner.rs:868-899` clone 3 `String` + 2 `Arc` mỗi delta rồi drop.
  - `crates/mehh-tools/src/read.rs:381-388`: tiếp tục đọc đến 50 MiB sau `stop_line`/`output_capped`. `grep.rs:838-985`: spawn/join `min(cpus, 64)` OS thread mỗi lệnh. `core/index.rs:92-184`: thiếu single-flight, bị shell đọc làm invalid. `session_search.rs:668-702`: file active đổi `(mtime, len)` mỗi turn làm bust toàn bộ BM25 corpus cache 64 file.
- **Trục 4 (TUI Streaming & Memory):**
  - `crates/mehh-interactive/src/events/mod.rs:1196-1240`: `Event::Mouse` (kể cả `MouseEventKind::Moved`) gọi `drain_signals_before_input` và đặt `dirty |= drained_any`, phá vỡ hoàn toàn giới hạn 80 ms khi rê chuột.
  - `crates/mehh-interactive/src/events/signals.rs:83-85,1459-1488`: `record_thinking_elapsed_if_missing` chạy 2× `rposition` + 2 mutex lock trên mọi `TextDelta`.
  - `crates/mehh-interactive/src/render/markdown.rs:597-655`: `append_markdown_prefix_mid` deep-clone toàn bộ `prefix_lines` mỗi block commit; `sanitize_terminal_text_cow` quét lại từ byte 0 và tắt fast-path khi có 1 byte `\r`/ESC/Bidi; code block/list/expanded thinking thiếu split incremental -> $O(N^2)$.
  - `crates/mehh-interactive/src/state.rs:135,868-891`: `state.items` & `transcript_cache` vô hạn giữa các lần compaction; `output_preview` không giới hạn bytes/dòng; `diff` lưu đủ `64 KiB` dù chỉ vẽ 24 dòng; `paste_burst.rs:7-121` trễ cứng `20–25 ms` trên mọi phím gõ; `ansi.rs:357-363` fallback `strip_ansi` khi dòng emoji đi kèm scrollbar màu `┃`; `crates/mehh-tui/src/components/editor.rs:466` rò rỉ `pastes` khi `Ctrl+C`/xóa chip.
- **Trục 5 (Reliability & Recovery):**
  - `crates/mehh-coding-agent/src/subagent/mod.rs:934-956`: `SubagentTool` không override `execution_mode()`/`scheduling_policy()`, nên 2 lời gọi `subagent(mode="coding")` cùng turn chạy song song trên `cwd` (trong khi batch `tasks` ép `local_permits = 1`).
  - `crates/mehh-coding-agent/src/subagent/runner.rs:1639-1663,1754-1845`: timeout/cancel/lỗi finalize vứt bỏ toàn bộ `files_touched` & `all_messages` dù file đã bị sửa trên đĩa.
  - `crates/mehh-agent/src/agent_loop.rs:562-583` & `prompt.rs:1985-2122`: parent `AgentSession` không bao giờ escalate Worker→Lead khi gặp `429`/`529`/`StopReason::Error`; `sse_driver.rs:260-345` không retry lỗi trước visible delta; không có circuit breaker.
  - `crates/mehh-agent/src/agent_loop.rs:589-646`: text-only `StopReason::Length` kết thúc im lặng; lần truncate tool call thứ 2 ghi đè `Usage::default()` che mất `is_overflow_turn`; `agent_loop.rs:596-667` vẫn chạy tool dù `saw_stop_sequence` giữ `StopReason::Stop`.
  - `crates/mehh-coding-agent/src/agent_session/compaction.rs:804-828`: `run_prepared_compaction` lỗi tại `?` dòng 819 làm bỏ qua `truncate_kept_after_overflow(false)`.
  - `crates/mehh-coding-agent/src/verification_state.rs:610-650` & `post_edit_check.rs:715,1462`: gate tắt compile-time khi thiếu `MEHH_BENCH_VARIANT`; `classify_verification` quá hẹp; L1 flush error tại `finish_turn` không quay về LLM; L0 `JsTs` báo lỗi giả dấu nháy đơn JSX; Go L1 tạo `GOCACHE` rỗng mỗi batch.
- **Trục 6 (Security Precision, UX & MCP):**
  - `crates/mehh-coding-agent/src/tool_inspection.rs:1240-1256`: `SAFE_COMMAND_PATTERNS` neo cứng `$` cho `git`/`cargo`, thiếu `(?i)` cho PowerShell, thiếu `rg`/`fd`/`head`/`tail`/`wc`/`jq`/`sed -n`. `mehh-execpolicy/src/lib.rs:242-278,2073-2119` chặn pipeline đọc, `2>/dev/null`, `HEAD~1`, mid-token quote trên Windows, và chỉ cho lưu "Always Allow" cho `git status`, `git rev-parse`, `ls`.
  - `crates/mehh-coding-agent/src/tool_inspection.rs:1982-2015`: `detect_outbound_egress_for_tool` chỉ chạy bên trong nhánh `if let Some(rule_verdict)` khi `self.mode != PermissionMode::Auto`; khi không có rule khớp (`None`), luồng rơi thẳng xuống `PermissionMode::Auto => InspectionVerdict::Allow` (dòng `2012`), bỏ qua hoàn toàn exfil guard. Thiếu `CatastrophicGuard` cho destructive git/delete/disk/ACL.
  - `crates/mehh-ai/src/http_safety.rs:663,692` (`is_always_blocked_transport_header`, `insert_custom_headers_protected`) và `crates/mehh-ai/src/retry.rs:251,482` (`redact_error_body_compact`, `read_body_bytes_bounded`) đang ở mức `pub(crate)` -> cần promote `pub` để `mehh-mcp` tái sử dụng mà không nhân bản.
  - `crates/mehh-cli/src/bootstrap.rs:70-74` **từ chối** `--permission-mode auto` khi `!trusted`, trong khi `bootstrap.rs:77-80` cố tình giữ `--approve` ở `Auto` (không load `.mehh/` cục bộ) — cần ghi chú rõ sự khác biệt này ở `--help`/warning. `crates/mehh-cli/src/lib.rs:551-553` xác nhận tách `--approve` khỏi `--trust`; `tool_inspection.rs:3897-3919` biến `RequireApproval` không có `ApprovalHandler` (headless `-p`/`--mode json`) thành block cứng.
  - `crates/mehh-tools/src/apply_patch/tool.rs:27-30`: `apply_patch` **chỉ chấp nhận** `'*** Begin Patch' ... '*** End Patch'`, **từ chối** unified diff (`--- a/`/`+++ b/`) và binary diff.
  - `crates/mehh-cli/tests/anti_drift_guardrails.rs:3142-3161`: khóa cứng `semantic_nudge_enabled` (`tool_inspection.rs:2799-2803`) phải gate sau `option_env!("MEHH_BENCH_VARIANT")` (`"loop" | "bundle"`).
  - `crates/mehh-search/src/budget.rs:13-39,162,171` & `aggregator/orchestration_tests.rs:1504`: `Tokenizer::O200kBase` đang được export vô điều kiện kèm `.expect("supported bundled encoding")`; root `Cargo.toml:56` tắt default features của `mehh-search` nhưng `crates/mehh-search/Cargo.toml:37` đặt `default = ["schema"]`.
  - `crates/mehh-coding-agent/src/agent_session/tests.rs:1986-2025`: test hiện tại khóa hành vi `strip_recent_files_from_messages`. `crates/mehh-coding-agent/src/session/types.rs:460-465`: `SessionEntryKind::ContextEdit` chỉ lưu `{ target_id, replacement }`, không lưu `delta_tokens`.
  - `crates/mehh-coding-agent/src/agent_session/tests/tools.rs:151-210` & `crates/mehh-coding-agent/src/lib.rs:513,542`: test hiện tại dùng `Settings::default()` (`Auto`) + `faux_model()` (`tier: None`) -> `Guided` -> `ToolExposure::Full`, khẳng định 1 `mcp__*` tool + `list_mcp_resources` eager dưới `DEFERRED_MCP_TOOL_COUNT_THRESHOLD` (chưa có test riêng cho `Core4WithDeferred`/`Minimal`).
  - `crates/mehh-ai/src/http_safety.rs:228-247` chưa chặn `192.88.99.0/24` (khác `mehh-search/src/fetch/direct.rs:144`); `http_safety.rs:83-87` (`clean_host`) được dùng chung bởi `is_always_blocked_hostname` (`99`) và `is_loopback_host` (`106`).
  - `crates/mehh-ai/src/anthropic.rs:1374,1785,1939`: cờ `saw_stop_sequence` hiện là state nội bộ của `anthropic.rs`, chưa có field trên `AssistantMessage`.
  - `crates/mehh-search/src/fetch/direct/tests.rs:256-257`: test upstream hiện tại cho phép NAT64 (`64:ff9b::808:808`) và 6to4 (`2002:808:808::`) khi IPv4 nhúng là global (khác `mehh-ai/src/http_safety.rs:254-266,1177`); `direct.rs:207-211` ghi nhận chủ đích lọc non-global để hỗ trợ split-horizon DNS/CGNAT.
  - `crates/mehh-search/src/fetch/direct.rs:150-171,212-247`: `is_global_v6` bỏ sót ISATAP (`*:0000:5efe::/96`), cho phép 6to4/NAT64 public IPv4; `PublicResolver` lọc thay vì fail-closed khi DNS trả hỗn hợp.

---

## 3. Mục tiêu, Phi mục tiêu & Anti-Goals

### Mục tiêu (Goals)
1. Cung cấp hệ thống đo lường đa nền tảng (Windows/macOS/Linux) đủ trường (`startup_phases_ms`, `peak_rss_mb`, `ttft_ms`, `tool_exec_ms`, `sandbox_spawn_ms`, `speculative`, `cache_hit_ratio`, `total_tokens`, TUI `frame_render_p95_us`) mà giữ nguyên `schema_version: 1`.
2. Cắt bỏ chi phí thừa lớn nhất ở cả 6 trục: `ProxyPool` hit rate từ `0%` lên gần `100%`, loại bỏ walk `.env` vô ích trên Windows, chặn treo `NON_INTERACTIVE_ENV`, đưa render streaming TUI từ $O(N^2)$ về $O(\Delta)$, loại bỏ `~1.66 MiB` `.rodata` chết trong `mehh-search`, và giảm lãng phí token / phá cache.
3. Nâng tỷ lệ giải quyết task end-to-end bằng `ProviderCircuitBreaker`, cứu chuyển lỗi `429`/`529` trên parent session, bảo toàn tiến độ subagent khi timeout/cancel, vá race condition `coding` subagent, và mở khóa `git worktree` song song an toàn.
4. Giảm ma sát UX trong `SmartApprove` (pipeline đọc an toàn + mở rộng "Always Allow") đồng thời bịt lỗ hổng phá hủy dữ liệu/exfil trong `PermissionMode::Auto`.
5. Hỗ trợ MCP Streamable HTTP (`2025-03-26`/`2025-06-18`) đi 100% qua `http_safety` + `NetworkMode::Allowlist` và đồng bộ SSRF với `mehh-search`.

### Phi mục tiêu (Non-Goals)
- Không viết lại runtime sang `async-std`/`smol`/`monoio` hay ép Rust nightly.
- Không nhúng daemon thường trực (`mehhd`) để giữ CLI stateless.
- Không thêm cú pháp highlighting nặng (`syntect`/`tree-sitter`) hoặc `DECSTBM` scroll-region trong đợt này (chỉ xem xét sau khi Phase 3 xong và có số đo).
- Không bật mặc định `AutoModeClassifier` (gọi LLM phụ cho mọi tool call trong `Auto`).

### Anti-Goals (Thất bại ngay cả khi code chạy được)
- Nới lỏng fail-closed governance (để project `.mehh/` nâng quyền, để `http_safety`/SSRF có lối vòng, hoặc cấp `Auto` không kiểm soát cho lệnh hủy diệt).
- Bịa số liệu % cải thiện hoặc gộp nhiều PR lớn khiến không cô lập được hồi quy giữa các chỉ số (ví dụ tăng tốc nhưng phá `cache_hit_ratio`).
- Âm thầm làm gãy `EditTool` (`startAnchor`/`endAnchor`) hoặc phá `validate_sidecar` (`tools/bench/harbor_agent.py`).
- Nhúng QuickJS/Wasmtime, SQLite (`rusqlite`), hoặc crate `libc`/unapproved deps vào `Cargo.toml`.

---

## 4. Ràng buộc bất biến (Constraints)

1. **Rust stable + `tokio`**; giữ `workspace.lints.clippy` (`deny(unwrap_used, expect_used, panic, dbg_macro, todo, unimplemented, await_holding_lock)`). Không thêm `#[allow]`/`#[expect]` thiếu lý do hợp lệ.
2. **Strict 12-crate DAG** trong `workspace_guardrails.rs:278-333`; không tạo chu trình hay thêm `mehh-sandbox` trực tiếp vào `mehh-cli`.
3. **`unsafe` confinement:** Chỉ đặt trong `crates/mehh-sandbox/` (hoặc `crates/mehh-coding-agent/src/settings.rs`) kèm `// SAFETY:`.
4. **Centralized HTTP/SSE:** Mọi HTTP client mới ngoài `mehh-search` allowlist phải đi qua `mehh-ai/src/http_safety.rs`; SSE đi qua `sse_driver.rs` + `insert_custom_headers_protected`.
5. **AgentSession tool pools:** Mọi thay đổi đăng ký/deferral công cụ phải đồng bộ đủ 4 pools (`eager_builtin_source`, `deferred_builtin_tools`, `tools`, `deferred_catalog`) qua `rebuild_tool_exposure()`.
6. **Contracts:** Giữ `Stop -> ToolUse` (trừ `saw_stop_sequence`), guard `replace()` bằng `has_overflowed()`, giữ `schema_version: 1` ở `bench_summary.rs`, giữ tương thích `MEHH_BENCH_VARIANT` cho thí nghiệm A/B.
7. **Không thêm dependency ngoài workspace:** Chỉ tái sử dụng các crate đã nằm trong `[workspace.dependencies]` (ví dụ thêm `reqwest = { workspace = true }` vào `mehh-mcp/Cargo.toml`).
8. **Verification gate bắt buộc:** Mọi PR sau chỉnh sửa cuối phải chạy độc lập:
   `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts`.

---

## 5. Các phương án kiến trúc (Approaches)

| Phương án | Mô tả | Đánh đổi | Trạng thái |
|---|---|---|---|
| **A. Vá điểm nóng thuần túy (chỉ P0/P1 an toàn, hoãn tính năng)** | Chỉ làm PR-01 → PR-09 (đo đạc, `ProxyPool`, TUI streaming, `Auto` guard, lazy-init, token/cache, circuit breaker, tool I/O); hoãn `git worktree`, Streamable HTTP MCP, TUI virtualization. | Rủi ro cực thấp, ra kết quả sớm nhất, ít PR; nhưng chưa giải quyết song song hóa `coding` subagent và thiếu kết nối remote MCP hiện đại. | Cân nhắc (có thể dừng sau Phase 2 nếu ưu tiên ship sớm) |
| **B. Triển khai toàn diện theo 3 pha PR độc lập (PR-01 → PR-13)** | Đo mốc sau PR-01; chốt toàn bộ P0/P1 ở Phase 1–2 (mỗi PR 1–3 crate, dễ bisect và rollback); triển khai tính năng ROI cao (`worktree`, Streamable HTTP, TUI LRU/virtualization, verification polish) ở Phase 3. | Vừa giữ an toàn tuyệt đối (cắt nhỏ PR, không big-bang, có thể dừng/ship bất kỳ lúc nào sau Phase 1 hoặc Phase 2), vừa hoàn thiện trọn bộ lộ trình 6 trục trong một bản spec nhất quán. | **Đề xuất của tác giả spec** (chờ người dùng xác nhận khi duyệt spec) |
| **C. Tái cấu trúc nền tảng lớn (`mehhd` daemon, SQLite FTS5, `syntect`, BPE crate riêng)** | Xây daemon giữ warm process/index, nhúng SQLite cho session search, dùng `syntect`/`tiktoken-rs` trực tiếp ở `mehh-coding-agent`. | Phá vỡ ràng buộc chống phình & không thêm dep nặng; tăng diện tích tấn công và độ phức tạp vòng đời; trái invariant cốt lõi của Mehhcode. | **Loại bỏ** |

**Lý do chọn Phương án B:** Cho phép người dùng quyết định tiến độ từng pha (Phase 1 có thể ship độc lập ngay sau 4 PR) mà vẫn khóa chặt hợp đồng giữa các tầng (ví dụ `classify_readonly_pipeline` từ PR-04 được tái dùng trực tiếp bởi `core/index.rs` ở PR-09 và `verification_state.rs` ở PR-13; `count_tokens_cl100k` của `mehh-search` được tái dùng ở PR-06 sau khi cắt `vocab-o200k_base` ở PR-05).

---

## 6. Thiết kế chi tiết (Detailed Design)

### 6.1. Kế hoạch Đo Baseline & Harness (PR-01)

#### A. Các trường JSON additive trong `bench_summary.rs` (giữ `schema_version: 1`)
- `startup_ms: u64` — tổng thời gian từ dòng đầu `main()` đến ngay trước `prompt_content_with_expand` (hoặc Frame 0).
- `startup_phases_ms: { cli_parse_ms, model_registry_ms, tokio_init_ms, trust_settings_ms, provider_http_init_ms, session_new_ms, mcp_connect_ms, system_prompt_ms }` (mỗi trường `u64`).
- `peak_rss_mb: f64 | null` — giữ nguyên tên khóa, mở rộng sang Windows và macOS qua `crates/mehh-sandbox/src/process_metrics.rs`:
  - Linux: `/proc/self/status` `VmHWM:` (KiB ÷ `1024.0`, 0 `unsafe`).
  - Windows: `#[link(name = "kernel32")] extern "system"` `GetCurrentProcess` + `K32GetProcessMemoryInfo` trên `#[repr(C)] struct ProcessMemoryCounters` (`cb: u32`, `page_fault_count: u32`, và 8 trường `usize` — size assert `72 B` trên x64 / `40 B` trên x86), khởi tạo bằng `MaybeUninit::zeroed()`, kiểm tra return `!= 0`, trả `Some(peak_working_set_size as f64 / 1_048_576.0)`, kèm `// SAFETY:`.
  - macOS: `extern "C" { fn getrusage(who: i32, usage: *mut DarwinRusage) -> i32; }` (`RUSAGE_SELF = 0`) với layout `#[repr(C)]` chuẩn Darwin 64-bit (`DarwinTimeval { tv_sec: i64, tv_usec: i32, _pad: i32 }` × 2 + 14 trường `i64` -> **size assert `144 B`**, vì Darwin dùng `tv_usec: i32` + padding khác `suseconds_t: i64` trên Linux), khởi tạo bằng `MaybeUninit::zeroed()`, `ru_maxrss` tính bằng **bytes** -> `÷ 1_048_576.0`, kèm `// SAFETY:`.
  - Kiểm tra lại các Rust unit test của `bench_summary.rs` (nếu có trong module test riêng) đảm bảo không assert exact JSON key-set equality khi thêm field additive.
  - Re-export `pub use mehh_sandbox::process_peak_rss_mb;` tại `crates/mehh-coding-agent/src/lib.rs` (không thêm dep `mehh-sandbox` cho `mehh-cli`).
- `ttft_ms: { first: u64, p50: u64, p95: u64, samples: u64 }` — đo trong `UsageMeterProvider` từ lúc gọi provider đến event đầu tiên thuộc `TextDelta | ThinkingDelta | ToolCallStart`.
- `tool_exec_ms: { total: u64, p50: u64, p95: u64, by_tool: { <name>: { count, total_ms, p50_ms, p95_ms, max_ms, error_count } } }` — đo từ cặp `ToolExecutionStart`/`ToolExecutionEnd` trong `wrap_bench_event_listener`.
- `sandbox_spawn_ms: { count: u64, p50: f64, p95: f64, plan_p50: f64, proxy_hits: u64, proxy_misses: u64 }` — ring buffer 256 mẫu + atomic counters.
- `speculative: { spawned: u64, hits: u64, cancelled: u64, hit_rate: f64 }` — counters trên `SpeculativePool` đẩy qua `Arc<LoopTelemetry>` trên `AgentLoopConfig`.
- `cache_hit_ratio: f64` (`total_cached / max(total_input + total_cached + total_cache_write, 1)`), `cache_write_ratio: f64`.
- `total_tokens: u64`, `non_cached_tokens: u64` — `tools/bench/run.py` tự tính `tokens_per_solved_task` sau khi join với reward của verifier (không suy đoán `solved` từ `exit_status == 0`).
- **TUI microbench:** `FrameMetrics` ring buffer (512 mẫu) ghi `compose_us`, `markdown_us`, `diff_flush_us`, `total_frame_us`, `bytes_written_per_frame` cho test `#[ignore]` `bench_tui_streaming_frame_p95` (giả lập stream 100 tok/s + 500 dòng code block + mouse-move noise trên `VirtualTerminal`).

#### B. Lệnh chụp mốc chuẩn
```powershell
# Guardrails (chạy độc lập)
cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts

# Microbench history copy / CoW sẵn có
cargo test -p mehh-coding-agent --features bench-history --lib agent_session::bench::tests::dc_micro_measure -- --ignored --nocapture

# Bench runner self-test
python -m unittest tools/bench/test_execution.py

# Sau PR-01, thêm 3 microbench offline #[ignore]:
# - cargo test -p mehh-interactive --lib bench_tui_streaming_frame_p95 -- --ignored --nocapture
# - cargo test -p mehh-sandbox --lib bench_sandbox_prepare_and_proxy_pool -- --ignored --nocapture
# - cargo test -p mehh-coding-agent --lib bench_session_search_and_token_estimator -- --ignored --nocapture
```
Chụp mốc binary size & cold-start release dùng `--target-dir "$env:TEMP\mehh-bench-bin"` (dọn sau khi đo) để không khóa `target/debug/mehh.exe`.

---

### 6.2. PR-02 — `ProxyPool`, Cache `SandboxPlan`/Windows Token & `NON_INTERACTIVE_ENV`
- **Crates:** `mehh-ai`, `mehh-sandbox`, `mehh-tools`.
- **Thay đổi thiết kế:**
  - `crates/mehh-ai/src/http_safety.rs:228-247`: bổ sung chặn `192.88.99.0/24` (6to4 relay anycast) khớp với `mehh-search/src/fetch/direct.rs:144` và `ProxyIpFilterKind::StrictPublic`.
  - `ProxyPolicy` thêm `ip_filter: ProxyIpFilterKind` (`StrictPublic | AllowPrivate | Custom`). `StrictPublic` dùng hàm kiểm tra IP public nội bộ trong `mehh-sandbox` (khớp 100% với `mehh_ai::http_safety::is_private_or_local_ip`, bao gồm `192.88.99.0/24`). Đưa `ip_filter` vào `ProxyPolicyKey`.
  - `crates/mehh-tools/src/core/shell.rs:2083`: bỏ `ip_validator: Some(...)`, đặt `ip_filter: ProxyIpFilterKind::StrictPublic` để `ProxyPool::acquire` tái sử dụng proxy ngay lập tức (hit rate từ `0%` -> ~`100%` trong cùng policy).
  - `SandboxNetworkProxy`: giữ dọn dẹp đồng bộ best-effort trong `shutdown()`/`Drop` (tránh panic khi không có Tokio runtime, tránh race test và leak thread khi thoát); bổ sung `shutdown_async()` gọi `spawn_blocking` trên đường nóng async (teardown bình thường).
  - `SandboxPlan::prepare_for_backend(cfg, cwd, backend)`: trên Windows bỏ qua `find_env_files_bounded` và resolve `protected_paths`/`deny_read_paths` (giữ nguyên canonical `cwd` + `SandboxPolicy`).
  - Windows (`backend/windows.rs`): cache template restricted token theo `(low_integrity: bool, caller_sid_hash: u64)` trong wrapper `struct CachedTokenHandle(isize)` (`Send + Sync` với `// SAFETY:`: kernel `HANDLE` chỉ dùng read-only qua `DuplicateTokenEx` với primary-token access mask `TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT`, không mutate, không đóng trong vòng đời process — fallback về `make_restricted_token` nếu lỗi hoặc token caller đổi); bọc handle bản sao mỗi spawn trong RAII. Cache `current_token_sids()` + pipe SD; chỉ build `diagnostic_context` khi spawn lỗi hoặc exit `0xC0000142` kèm output rỗng.
  - Linux/macOS: cache `find_env_files_bounded` TTL `5s` (key `(canonical_cwd, root_mtime)`, invalidate ngay khi tool ghi/shell non-readonly chạy xong), cache `find_in_path("bwrap")`, WSL `/mnt/{a..z}`, và 11 toolchain `canonicalize()` của Seatbelt (`OnceLock`); đổi `ro_bound_protected` sang `HashSet<String>`.
  - `core/shell.rs`: tiêm hằng `NON_INTERACTIVE_ENV` (`GIT_TERMINAL_PROMPT=0`, `GIT_PAGER=cat`, `PAGER=cat`, `MANPAGER=cat`, `LESS=FRX`, `TERM=dumb`, `NO_COLOR=1`, `PIP_NO_INPUT=1`, `GH_PROMPT_DISABLED=1`, `DEBIAN_FRONTEND=noninteractive`, `HOMEBREW_NO_AUTO_UPDATE=1`, `GCM_INTERACTIVE=never`) khi biến chưa được user đặt; **cố tình KHÔNG đặt `NPM_CONFIG_YES=true`** (tránh cho `npx` âm thầm tải/chạy gói ngoài không ghim) và **KHÔNG ép `CI=true`** toàn cục (tránh đổi hành vi test/warning-as-error bất ngờ); cache `resolve_direct_exec_in_path`.
- **Fail-closed & Rollback:** Đổi `SandboxConfig` đổi `ProxyPolicyKey` -> evict proxy cũ ngay; `ip_validator.is_some()` vẫn ép ephemeral; cache `.env` hết TTL hoặc stat lỗi -> chạy full walk; `DuplicateTokenEx` lỗi -> fallback tạo mới.
- **Test:** Parity IPv4/IPv6 filter, reuse/evict `ProxyPool`, token template giữ nguyên `low_integrity` & disabled SIDs, lệnh `git log`/Python nhận env non-interactive không treo.

---

### 6.3. PR-03 — TUI Streaming $O(\Delta)$ & Chặn Throttle Bypass
- **Crates:** `mehh-tui`, `mehh-interactive`.
- **Thay đổi thiết kế:**
  - `events/mod.rs:1196`: bỏ qua `MouseEventKind::Moved` trước `drain_signals_before_input`; tách giá trị trả về thành `(had_streaming_delta, needs_immediate_render)` để phím bị bỏ qua không ép full redraw giữa stream.
  - `InteractiveState`: thêm `turn_thinking_recorded: bool` và `active_assistant_idx: Option<usize>` -> `record_thinking_elapsed_if_missing` kiểm tra $O(1)$, không quét `rposition` hay khóa mutex mỗi `TextDelta`.
  - Tách `thinking_rev` và `text_rev` trên `TranscriptCacheEntry` -> khi đang stream `TextDelta`, bỏ qua `hash_str_128(thinking)` và tái dùng `cached_thinking_lines`.
  - `StreamingMarkdownPrefix` (`render/markdown.rs`): đổi `prefix_lines: Arc<[String]>` sang `prefix_chunks: Vec<Arc<[String]>>` + `prefix_line_count: usize` -> commit block mới tốn $O(1)$. **Giữ cấu trúc phân đoạn `Vec<Arc<[String]>>` xuyên suốt `IncrementalMarkdownParts` -> `CachedTranscriptEntry` -> viewport render (tuyệt đối KHÔNG flatten thành 1 `Arc<[String]>`/`Vec<String>` mỗi frame, tránh tái sinh $O(N^2)$).**
  - Incremental sanitization: chỉ chạy `sanitize_terminal_text_cow(&text[cached.prefix_byte_len..], true)` thay vì từ byte 0 (chấm dứt việc 1 byte `\r`/ESC/Bidi đầu bài phá vĩnh viễn fast-path).
  - Streaming fenced code block & expanded thinking (`Ctrl+T`): tách và cache các dòng đã kết thúc `\n` vào `prefix_chunks`, chỉ wrap dòng cuối đang gõ; gặp fence đóng mới vẽ đường đáy `└────┘`.
- **Fail-closed & Rollback:** Phát hiện reference-link definition (`[id]:`) ở tail -> fallback full re-render an toàn 1 lần. Đổi `width`/`theme_generation` -> invalidate entry đang hiển thị.
- **Test:** Golden byte-for-byte parity giữa `render_markdown_incremental_parts` (kèm `\r`/ESC + code block 500 dòng) với full `mehh_tui::render_markdown` ở width `40, 80, 120`; `MouseEventKind::Moved` không kích hoạt `render_now`; microbench `bench_tui_streaming_frame_p95` phẳng theo độ dài response.

---

### 6.4. PR-04 — Gia cố `PermissionMode::Auto` & Read-only AST `mehh-execpolicy`
- **Crates:** `mehh-execpolicy`, `mehh-coding-agent`, `mehh-cli`.
- **Thay đổi thiết kế:**
  - `mehh-execpolicy/src/lib.rs`:
    - Bổ sung `SafeParseOptions` cho kiểm tra read-only (mặc định giữ chặt hành vi cũ): cho phép stderr-only sink/merge (`2>/dev/null`, `2>&1`, `2>$null`), `~` giữa token (`HEAD~1`), `{N}` sau `@` (`stash@{0}`), `#` không đầu từ (`echo C#`), và benign env prefix allowlist (`NO_COLOR`, `CLICOLOR`, `GIT_PAGER`, `PAGER`, `LC_ALL`, `LANG`, `RUST_LOG`, `CARGO_TERM_COLOR` — cấm tuyệt đối `LD_PRELOAD`, `DYLD_*`, `PATH`, `PYTHONPATH`, `NODE_OPTIONS`, `GIT_SSH_COMMAND`, `GIT_ASKPASS`, `HTTP_PROXY`, `RUSTC_WRAPPER`). **Trên PowerShell:** giữ fail-closed với mid-token double quotes và dấu nháy cong (`“”‘’„`) (tránh lệch parser giữa PowerShell 5.1 và 7+ theo `lib.rs:281-284`), chỉ xét mở rộng riêng nếu có test differential chứng minh an toàn trên cả PS 5.1 & 7+.
    - Thêm `pub fn classify_readonly_pipeline(dialect: ShellDialect, cmd: &str) -> ReadonlyVerdict`: mọi stage trong `|`/`&&` phải đạt `SafeReadOnly`, **và mọi đối số đường dẫn đều phải qua kiểm tra protected path (`.env`, `.ssh`, `.aws`, `.kube`, `.mehh`, ...) kể cả khi đạt `SafeReadOnly`**.
      - `git`: allowlist `status`, `diff`, `log`, `show`, `branch` (không `-d`/`-D`/`-m`/`-M`/`-c`/`-C`/`--delete`/`--move`/`--copy`), `rev-parse`, `blame`, `ls-files`, `ls-tree`, `cat-file`, `describe`, `shortlog`, `grep` (cấm `-O`/`--open-files-in-pager`), `remote -v`, `stash list`, `tag -l`/`--list`, `--version`; **cấm tuyệt đối** `-c`, `--config-env`, `--exec-path`, `--ext-diff`, `--textconv`, `--output`/`--output=*`, `-o`, `--no-index`, `--paginate`, `--pager`, `--git-dir`, `--work-tree`.
      - Tiện ích POSIX: `rg`/`fd`/`grep` (cấm `--pre`, `--exec`, `-x`, `-X`, `-f`/`--file`), `cat`/`head`/`tail`/`wc` (cấm `--files0-from`), `uniq` (**tối đa 1 positional arg**, cấm `<in> <out>` ghi đè!), `diff`/`cmp`/`comm`/`cut`/`tr`/`nl`/`stat`/`file`/`realpath`/`basename`/`dirname`/`uname`/`pwd`/`which`/`echo` (cấm `-i`, `-o`, `--output`); `sed -n` (cấm `-i`, `-f`, `w`, `W`, `r`, `R`, `e`, `;`); `cargo tree|metadata|pkgid|version|--version` (cấm `--config`, `-Z`, `--manifest-path` ngoài cwd); `rustc/node/python/go --version`.
      - PowerShell (`(?i)`): `Get-ChildItem`/`gci`, `Get-Location`/`gl`, `Get-Content`/`gc`, `Select-String`/`sls`, `Test-Path`, `Get-Item`/`gi`, `Select-Object`, `Measure-Object`, `Sort-Object`, `Resolve-Path` (**loại trừ `where` và `Where-Object`** vì trên PowerShell `where` là alias của `Where-Object` có thể chạy `{scriptblock}`!). Sửa `safe_listing_args_benign` để cho phép glob `*.rs` trong `cwd` và cờ `dir /b /s /a`.
    - **KHÔNG mở rộng `safe_rule_prefix_with_dialect` thành 2-token `Allow` prefix rộng** (`rg`, `fd`, `git diff`, `cargo test`, `pytest`, `npm test`, `jq`, `head`, `tail`, `wc`): tránh tái mở lỗ hổng RCE/ghi file/đọc secret qua rule persist (`is_dangerous_argv` chỉ chạy lúc lưu rule, không chạy khi match rule!). Giữ nguyên phạm vi chặt (`git status`, `git rev-parse`, `ls`) và sửa bug `-c` khớp nhầm `-C`/`-color`; việc giảm false-prompt được giải quyết an toàn theo từng lần gọi qua `classify_readonly_pipeline`.
  - `tool_inspection.rs` (`SecurityInspector` — Priority 1 chạy cả ở `Auto`):
    - **Thứ tự đánh giá bắt buộc (`tool_inspection.rs:1982-2015`):** Chạy `CatastrophicGuard` **và** `detect_outbound_egress_for_tool` **BÊN NGOÀI** nhánh `if let Some(rule_verdict)` (ngay sau cổng `Chat` ở dòng `1982`), nâng cả `Allow` từ `PermissionStore` lẫn fallback `PermissionMode::Auto => Allow` (dòng `2012`) lên `RequireApproval`, đồng thời giữ nghiêm ưu tiên `Deny`/`NeverAllow` cao hơn `RequireApproval`.
    - Các nhóm `CatastrophicGuard`:
      1. Destructive Git: `git push -f/--force/--force-with-lease/--mirror/--delete/:branch`, `git reset --hard`, `git clean -f/-fd/-fdx`, `git checkout -- .`, `git restore .`, `git branch -D`, `git filter-branch`/`filter-repo`.
      2. Destructive Delete: mở rộng `is_catastrophic_delete_target` thêm `.`, `./`, `..`, `../`, `.git`, `/etc`, `/usr`, `/var`, `/home`, `/Users`, `/boot`, `C:\Windows`, `C:\Users`, `C:\Program Files`, `$env:APPDATA`, `$env:LOCALAPPDATA`; thêm `find ... -delete` và `find ... -exec rm`.
      3. Disk / Raw Device / ACL / System: `Format-Volume`, `Clear-Disk`, `Remove-Partition`, `Initialize-Disk`, `diskpart`, `bcdedit`, `vssadmin delete shadows`, `format <drive>:`, `dd ... of=\\.\PhysicalDrive*`, `dd ... > /dev/*` (kiểm cả redirect target), `wipefs`, `shred /dev/*`, `blkdiscard`, `fdisk`, `parted`, `sgdisk`, `diskutil eraseDisk`, `zpool destroy`, `chmod -R 777/000 /`, `chown -R ... /`, `icacls ... /grant Everyone:F /T`, `shutdown`, `Stop-Computer`, `kill -9 -1`.
      4. Exfil / Upload / Publish trong `Auto`: áp dụng cho `curl -d @`/`-F ...=@`/`--upload-file`, `wget --post-file`, `Invoke-RestMethod -InFile`, `scp`, `rsync` remote, `nc`/`ncat`/`socat`, `gh gist create`, `aws s3 cp`, `npm publish`, `cargo publish`, `terraform destroy`, `kubectl delete`.
      5. Mở rộng protected paths: `~/.aws/credentials`, `~/.kube/config`, `~/.gnupg`, `~/.netrc`, `~/.npmrc`, `~/.pypirc`, `~/.docker/config.json`, `~/.git-credentials`, `~/.config/gh/hosts.yml`.
  - `bootstrap.rs:70-80`: giữ `--approve` ở `PermissionMode::Auto` (kể cả khi `!trusted`, vẫn KHÔNG load `.mehh/` cục bộ) để không phá quy trình headless `-p --approve` hiện có (ghi chú rõ ở `--help`/warning sự khác nhau với `--permission-mode auto` bị từ chối khi `!trusted` tại `70-74`).
- **Fail-closed & Rollback:** Bất kỳ `$(...)`, backtick, `<(...)`, redirect ghi file, cờ không rõ, hoặc protected path đều rơi về `RequireApproval`. Project `permissions.json` chỉ được siết.
- **Test:** 70+ vector cho `classify_readonly_pipeline` (35 sạch, 35 bypass gồm `uniq a b`, `git diff --output=/tmp/x`, `git grep -O`, `sed -n '1r /etc/passwd'`, PowerShell `where { ... }`, `cat ~/.ssh/id_rsa`, `rg -f ...`, `jq --rawfile`); 20+ vector `CatastrophicGuard` & exfil **cả khi không có rule lẫn khi có rule `Allow` rộng** trong `Auto` (và xác nhận `NeverAllow` vẫn thắng); xác nhận `safe_rule_prefix_with_dialect` từ chối lưu rule 2-token rộng.

---

### 6.5. PR-05 — Cold-Start Lazy-Init & Cắt `>1.7 MiB` Bloat `mehh-search`
- **Crates:** `mehh-search`, `mehh-ai`, `mehh-tools`, `mehh-coding-agent`, `mehh-interactive`, `mehh-cli`.
- **Thay đổi thiết kế:**
  - `crates/mehh-search/Cargo.toml`: chuyển `vocab-o200k_base` (`814,833 B` — dead trong Mehhcode) và `external-bangs` (`846,105 B` — dead trong Mehhcode, stub trả `None`/rỗng ở `aggregator.rs:575` và `query.rs:182,187` khi feature tắt) sang optional features tắt mặc định. Riêng **`brotli`** và **`rustls-tls-native-roots`** không phải dead bloat: chuyển sang optional features opt-in với đánh đổi ghi rõ (tắt `brotli` bỏ giải nén `Content-Encoding: br`; tắt `rustls-tls-native-roots` bỏ custom CA doanh nghiệp/OS và chỉ dùng `webpki-roots`).
  - **Xử lý tương thích không panic (`budget.rs:13-58`):** giữ nguyên biến thể enum `Tokenizer::O200kBase` (tránh phá `match` exhaustive), tách API fallible `try_encoding()`/`try_count()`/`try_truncate_to_tokens()` trả `Err("o200k_base feature disabled")` thay vì `.expect(...)` panic (giữ non-panicking caller `research/budget.rs:792,822`, `research/mod.rs:180,231`, `research/executor.rs`, `plugins/builtin.rs` kiểm tra feature hoặc trả lỗi), và gắn `#[cfg(feature = "...")]` lên các test phụ thuộc `o200k_base`/`external_bangs` (`budget.rs:162,171,188`, `aggregator/orchestration_tests.rs:1504`).
  - Gộp 5 `reqwest::Client` lúc init `WebRuntime` (`web/mod.rs:444-470` + `Searcher::new`) xuống tối đa 2: lazy `embed_client` (chỉ tạo khi `embedding_url.is_some()`), chia sẻ `Arc<PageReader>`.
  - Truyền `Arc<ModelRegistry>` từ `bootstrap_session` vào `AgentSession::new_with_options` -> triệt tiêu lần đọc đĩa thứ 2 cho `auxiliary_model` (`mod.rs:1126-1148`) và interactive faux mode. Fast-path khi `-m <provider>/<id>` khớp built-in (vẫn đọc `models.json` nếu tồn tại để giữ user override, chỉ bỏ đọc `discovered-models.json`).
  - Tokio runtime: `--login` và `-p`/`--mode json` khi `--no-tools` dùng `worker_threads(2.min(cpus))`.
  - Lazy `OnceLock<reqwest::Client>` trên các `LlmProvider` (`anthropic`, `openai`, `openai_responses`) — không init rustls/TLS trước khi thực sự gọi mạng.
  - Tính `canonical_cwd` đúng 1 lần ở `bootstrap_session` truyền xuống `trust`, `session_dir_for_cwd`, `SessionSpillRegistry`, `discover_context_files`.
  - Trên `-p`/`--mode json`: chỉ load prompt templates khi prompt bắt đầu bằng `/`; bỏ `PermissionStore` & `SessionSpillRegistry` khi `--no-tools`; bỏ `fs::metadata` trong `SecurityAuditLog::new` khi `enabled == false`.
  - Trong `build_subagent_tool`: tái dùng `Arc` read-only tools thay vì gọi lại `select_coding_tools_with_options` đầy đủ.
  - Interactive TUI pre-frame-0 (`events/mod.rs`): kiểm tra built-in theme `"dark"`/`"light"` trước khi chạm đĩa; dời `load_prompt_history()`, `spawn_warm_file_paths_cache()` và non-Windows `supports_keyboard_enhancement()` sang **sau Frame 0**.
  - `crates/mehh-cli/src/lib.rs`: rút `FIRST_READ_IDLE_WINDOW` cho supplementary stdin (khi đã có explicit prompt arg) từ `500 ms` xuống `50 ms`, hoặc bổ sung cờ `--no-stdin` (kiểm chứng với test piped stdin hiện có).
- **Test:** Không load `ModelRegistry` 2 lần khi có `auxiliary_model`; custom `models.json` override cho built-in vẫn hoạt động; `-p "/template"` vẫn expand; đo lại `startup_phases_ms` & binary size sau PR-05.

---

### 6.6. PR-06 — Hybrid Offline BPE + Anchored EMA & Ổn Định Prompt Cache
- **Crates:** `mehh-ai`, `mehh-tools`, `mehh-coding-agent`.
- **Thay đổi thiết kế:**
  - **Token estimator 3 tầng (0 bytes tăng binary):**
    1. *Tầng 1* (`crates/mehh-coding-agent/src/token_estimator.rs`): 1-pass UTF-8 FSM (`ASCII word ÷ 4.2` + tách Camel/snake, digits `÷ 3.0`, indent `÷ 4.0`, code/JSON punctuation `0.85/char`, 2B Latin có dấu hiệu chỉnh ~`0.55/char` cho văn bản tiếng Việt thực tế thay vì chỉ khớp `"é".repeat(400)`, 3B CJK `1.5/char`, 4B emoji `2.5/char`, `+6 tok/message` framing, `+8 tok` tool metadata, tính `thinking_signature` base64 `÷ 4`). Cache theo `(content_hash, model_family)`.
    2. *Tầng 2* (`mehh-tools::count_tokens_cl100k` re-export `mehh_search::budget::count_tokens(..., Tokenizer::Cl100kBase)` — đúng DAG `mehh-search -> mehh-tools -> mehh-coding-agent`, 0 byte bloat vì `cl100k_base` đã được link sẵn): chỉ gọi cho biên `>= 60%` khi chưa có anchor, `estimate_tool_definitions_tokens` (cache theo schema hash), và `serialized_conv` trong `summarization_target` (`compaction.rs:1049-1056`).
    3. *Tầng 3* (Delta-preserving anchor + EMA, **không đổi JSONL schema**): trong `effective_context_tokens_for_entries` (`compaction.rs:126-177`) và `project_token_summary` (`session/projection.rs:514-565`), **luôn hủy anchor qua mọi ranh giới `Compaction` hoặc đổi model xảy ra sau anchor**; chỉ trừ delta `old_tokens - new_tokens` của `ContextEdit` có `target_idx` nằm trong `[last_compaction_idx, anchor_idx]` (replay `active_entries` theo thứ tự để xử lý edit dây chuyền & `replacement: None`, fallback về estimator nếu underflow). Chỉ cộng `a.usage.output` sau khi xác minh provider đó **không** gộp thinking token bị lược bỏ ở turn sau vào `usage.output` (nếu có, chỉ ước lượng visible text + tool calls). Cập nhật EMA per-`(provider, model)` (`0.7 * old + 0.3 * ratio`, clamp `[0.65, 1.85]`).
  - Sửa `prompt.rs:1969-1977`: gọi `on_new_external_user_prompt` **trước** `run_proactive_compaction_inner(false)`; bổ sung check proactive compaction bên trong `prepare_next_turn` (tránh nổ overflow khi đổi Lead 200k -> Worker 64k); siết `rewound_turn_start` (`compaction.rs:987-997`) cap `1.35 × keep_recent_tokens`.
  - **Khóa ổn định prompt cache:**
    1. Không sửa ngược rồi strip `<recent_files>` ở `prompt.rs:1625,1673` -> **persist một lần** `<recent_files>` thành `SessionEntryKind::CustomMessage` (`session/types.rs:455`, ẩn khỏi khung chat user trên TUI & gắn tag bỏ qua khi đánh chỉ mục câu hỏi `session_search`) ngay sau compaction (giữ prefix cache ổn định tuyệt đối sang prompt N+1 mà không cần thêm slot wire mới ở `mehh-ai`; cập nhật test `agent_session/tests.rs:1986-2025`).
    2. Cache-aware pruning: chỉ chạy proactive epoch masking khi `saved_tokens * expected_turns > suffix_after_edit * cache_write_multiplier` hoặc `ctx >= 82%`; gộp mask ngay trước compaction ở `Guided` (`75%` thay vì phá cache 2 lần ở `68%` và `92%`).
    3. `LeadWorkerManager`: tách `prompt_cache_key` theo role (`format!("{session_id}:lead")` / `":worker"`), và khi `sticky == true` + cache còn nóng + `ctx > 20k`, hỗ trợ giữ worker ở follow-up prompt (tránh ping-pong).
    4. Subagent (`subagent/runner.rs:806-811`): dời `parent_handoff` từ `system_prompt` sang đầu `UserMessage` đầu tiên; chia sẻ `cache_session_id` theo `(parent_session_id, mode)` cho các subagent đọc tuần tự.
    5. OpenAI Responses (`openai_responses.rs:175-210`): đưa compaction summary vào `input[0]` (`role: "developer"`) thay vì nối vào `instructions`.
    6. `[meter:]`: kiểm tra suffix tránh lặp trên Case B retry; không persist dòng `[meter:]` lặp dài vào lịch sử.
    7. `Core4WithDeferred` (chỉ áp dụng ở profile `Minimal` — còn `Full`/`Guided` vẫn giữ `< 10` MCP tools eager để tiện zero-hop): đưa **toàn bộ `mcp__*` và 3 MCP resource tools** vào `deferred_catalog` mặc định (chỉ giữ `always_load_tools` eager) để prefix tool cache-invariant tuyệt đối, không bị lật ngưỡng khi server reconnect. Lưu ý: `agent_session/tests/tools.rs:151-210` và `lib.rs:513,542` chạy ở `Guided`/`Full` nên **không bị vỡ** — giữ nguyên chúng và **thêm test mới** dùng `faux_frontier_model()` / `Minimal` xác nhận deferral toàn bộ MCP đồng bộ cả 4 tool pools (kể cả `subagent_child_tools`).
- **Test:** Sai số estimator so với `cl100k_base` trên corpus Rust/JSON/tiếng Việt/CJK/emoji/`thinking_signature` (cập nhật `compaction/tests.rs:253`); giữ anchor qua `ContextEdit`; 5 turn liên tiếp prefix bytes bất biến (`0` cache bust ngoài compaction); không lặp `[meter:]`; đồng bộ 4 tool pools.

---

### 6.7. PR-07 — Cắt Wasted Tokens từ Tool Outputs
- **Crates:** `mehh-tools`, `mehh-mcp`, `mehh-coding-agent`.
- **Thay đổi thiết kế:**
  - `edit` / `apply_patch` / `undo_edit`: giữ full diff (`<= 64 KiB`) ở `details["diff"]` cho TUI, còn `content` gửi về LLM chỉ trả tóm tắt gọn (`Updated <path> (+A -D lines, Lx-Ly)` + snippet `<= 20` dòng khi cần).
  - `read`: giảm inline cap xuống `48 KiB` + spill phần vượt kèm hướng dẫn đọc `offset`/`limit`. **Quyết định tương thích:** giữ nguyên `N#xx|` khi `raw: false` để không làm vỡ `EditTool` `startAnchor`/`endAnchor` (`edit.rs:614`); bổ sung tùy chọn `anchors: bool` (mặc định `true` để tương thích ngược, `false` trả `N|` gọn cho tác vụ thuần đọc) và khuyến nghị rõ trong schema.
  - `grep`: giảm inline cap xuống `32 KiB` + spill; nhóm kết quả theo file (`path\n  L10: ...`) thay vì lặp path mỗi dòng.
  - `core/shell.rs`: mở rộng `compress_shell_output_semantic` tự động gộp run `>= 10` dòng pass test (`test ... ok`, `PASSED`, `PASS `) và dedupe warning lặp lại — giữ nguyên 100% dòng lỗi/FAIL/panic/summary.
  - `web/html_markdown.rs`: thêm `<nav>`, `<header>`, `<footer>`, `<aside>`, `<form>`, `<dialog>`, `<svg>` vào skip-list (khi trang có nội dung chính); khi `>8k` chars và không có `intent`, trả heading map + excerpt `8k` + spill path thay vì gửi cả map lẫn `20k`.
  - `mehh-mcp/src/tool_adapter.rs`: schema slimming bỏ `$schema`, `title` trùng tên field, `additionalProperties: false` thừa; giới hạn `description <= 512 B` và `schema <= 8 KiB` cho eager tools.
- **Test:** Snapshot output gọn giữ 100% ngữ nghĩa lỗi và `details["diff"]` đầy đủ cho TUI; `EditTool` `startAnchor`/`endAnchor` không hồi quy; `grep` gom nhóm chính xác; `html_markdown` giữ nội dung `<main>`/`<article>`.

---

### 6.8. PR-08 — Reliability & Self-Healing Core (không bao gồm `worktree`)
- **Crates:** `mehh-ai`, `mehh-agent`, `mehh-coding-agent`, `mehh-interactive`.
- **Thay đổi thiết kế:**
  - Khóa tuần tự ngay `subagent(mode="coding" | "evaluator")`: override `scheduling_policy()` trả `ToolExecutionMode::Sequential` (cũng fail-closed khi thiếu `mode`) + thêm `coding_write_lock: Arc<tokio::sync::Semaphore>` (1 permit) trong `SubagentControl`.
  - Bảo toàn tiến độ subagent khi timeout/cancel/finalize fail (`subagent/runner.rs:1638-1666`): duy trì struct sống `Arc<Mutex<ChildProgress>>` (cập nhật trực tiếp `files_touched`, `files_read`, `last_tool_errors`, `last_assistant_excerpt` cap `2 KiB` trong tool hook/event listener mỗi khi tool xong) — để **kể cả khi `loop_fut` không unwind kịp `SUBAGENT_KILL_GRACE`/`SUBAGENT_CANCEL_GRACE`**, kết quả lỗi vẫn trả đầy đủ `structured_content` kèm `dirty_workspace: !files_touched.is_empty()`. Thêm `BATCH_MAX_WALL_SECS = 600` và `fail_fast_on_dirty_error`.
  - `crates/mehh-ai/src/circuit_breaker.rs`: `ProviderCircuitBreaker` 3 trạng thái `Closed -> Open { until } -> HalfOpen { probe_in_flight }` (mở khi `>= 3` lỗi `429`/`529`/`503`/timeout trong `60s`, cooldown `30–60s`, half-open 1 probe, backoff cap `120s`; không tính `400`/`401`/`403` hay cancel user). **Key theo `(provider, base_url_origin, model_id)`** (tránh 3 lỗi `529` trên `worker_model` mở luôn circuit chặn `lead_model` cùng provider!) và **inject `Option<Arc<ProviderCircuitBreaker>>`** vào session/manager thay vì static global duy nhất (tránh các unit test chạy song song nhiễm chéo trạng thái `429`/`503`).
  - Mid-stream SSE retry (`sse_driver.rs:260-345`): truyền factory closure mở lại kết nối HTTP (vì `drive_sse_byte_stream_with_timeout` hiện chỉ nhận `byte_stream: S` đã mở), dùng cờ `started: bool` chống phát trùng `AssistantMessageEvent::Start`; chỉ retry tối đa 2 lần khi nhận `overloaded_error`/EOF/TCP reset **trước** khi phát bất kỳ `TextDelta`/`ToolCallStart` nào.
  - Parent `AgentSession` error rescue (`prompt.rs` & `signals.rs`): khi `run_agent_loop` trả `429`/`529`/circuit-open/timeout, gọi `lead_worker.record_turn_outcome(stop_reason, false)` và **chỉ chuyển giữa `worker_model` và `lead_model` đã được cấu hình sẵn trong `LeadWorkerManager`** (tối đa 1 lượt rescue nếu model đích thuộc circuit chưa `Open`; không tự nhảy sang provider khác chưa cấu hình để bảo vệ billing/data residency).
  - Empty & thinking-only: thêm `AssistantMessage::has_visible_output_or_tools()`; retry tối đa `MAX_EMPTY_RETRIES = 1` kèm escalate; `has_progress_before_overflow` chỉ true khi có visible text/tool call; `transform_messages.rs` strip thinking-only assistant turn trước khi gửi lại.
  - Text-only `StopReason::Length`: nếu cắt giữa code block/dở câu -> auto-continue tối đa `MAX_LENGTH_CONTINUATIONS = 1`, sau đó hiện cảnh báo `[truncated: max_tokens reached]`.
  - 2nd truncated tool call (`agent_loop.rs:609-643`): giữ `usage = assistant_message.usage.clone()` (hoặc check `is_context_overflow` ngay ở turn 1) để không che overflow.
  - Hợp đồng `Stop -> ToolUse`: thêm field additive `pub saw_stop_sequence: bool` (default `false`) trên `AssistantMessage` (wire `#[serde(default)]`, populate ở `anthropic.rs:1374,1785,1939` và `false` ở sibling providers) để `agent_loop.rs:596-667` **không** chạy tool khi `stop_reason == StopReason::Stop && saw_stop_sequence`.
  - Fallback compaction (`agent_session/compaction.rs:819`): `run_prepared_compaction` lỗi -> rơi thẳng về `truncate_kept_after_overflow(false)` (mở rộng cắt cả oversized `User`/`Assistant` message khi hết `ToolResult`).
- **Test:** State machine `ProviderCircuitBreaker`; mid-stream retry 0-delta vs sau-delta; parent Worker 529 -> Lead rescue; 2 `coding` subagent cùng turn chạy tuần tự; timeout subagent trả `files_touched`; 2nd truncate không che overflow; `Stop` + `tool_calls` không chạy tool; compaction lỗi -> deterministic truncation.

---

### 6.9. PR-09 — Agent Loop Throughput, Subagent Speculation & Tool I/O
- **Crates:** `mehh-agent`, `mehh-tools`, `mehh-coding-agent`.
- **Thay đổi thiết kế:**
  - Wire `can_speculate_tool_call` trong `SubagentTool::wire_child_hooks` bằng `InspectionManager::inspect_sync`; kích hoạt poll ngay sau `ToolCallEnd` trong `stream_assistant_response` (`agent_loop.rs:1209-1225`); đưa `session_search` vào `ConcurrencyBucket::Scan`.
  - Populate `cached_tool_defs: Some(Arc<[ToolDefinition]>)` theo `tools_generation`; validate `tool_call.arguments` 1 lần duy nhất thành `ValidatedToolCall`; bỏ re-scan `extract_transcript_intents` khi `SpeculativePool` hit với cùng `permission_epoch`; dùng `Arc<AgentToolResult>` / `&AgentToolResult` cho `after_tool_call`; chuyển `partial.clone()` vào trong `if let Some(on_event)`; match `AgentEvent` trước khi clone metadata ở `subagent/runner.rs:868-899`.
  - `read.rs:381-388,417-442`: early-stop sau `stop_line`/`output_capped` (luôn đọc ít nhất 8 KiB đầu để bắt NUL/UTF-8); đổi footer từ khẳng định `"of N lines"` chính xác sang `has_more` / lower-bound (`>= N lines`, kèm `file_size_bytes`) và cập nhật các test đang assert exact `total_lines` cho file lớn (`> 1 MiB`); `apply_patch/tool.rs:584,642,679` dùng `Arc::clone(&orig_bytes)`; `core/fs.rs` pre-allocate `Vec::with_capacity`.
  - `grep.rs`: pool tái sử dụng `min(cpus, 8)` (hoặc `spawn_blocking` có semaphore) thay `std::thread::scope` mỗi lệnh; bỏ double `file.metadata()`.
  - `core/index.rs`: thêm single-flight coalescing; chỉ invalidate cache khi lệnh shell **không** phải `SafeReadOnly` (dùng `classify_readonly_pipeline` từ PR-04).
  - `session_search.rs`: tách 2 tầng (`frozen_corpus` cho 63 file cũ + `active_session_overlay` đọc nối từ `last_parsed_offset` chỉ trên các dòng đã kết thúc bằng `\n`). **Đảm bảo khớp điểm BM25 full-scan:** lưu `df` map + `total_docs` + `total_len` cho `frozen_corpus` và cộng gộp `df`/`N`/`avgdl` toàn cục với overlay ở thời điểm truy vấn (không query 2 `Bm25Index` rời rạc!). Reset `last_parsed_offset = 0` khi đổi active session, file bị truncate, bị rewrite/compaction (phát hiện qua hash 1 KiB đầu + header ID) hoặc file non-active thay đổi `(mtime, len)`. Bỏ `index_text` trùng RAM; LRU 16 entry cho `search_spill`; cache metadata `(path, mtime, len)` cho `list_sessions_in_dir`; bỏ double `symlink_metadata`.
  - `subagent_lifecycle.rs`: throttle `prune_old_manifests_preserving` mỗi `60s`.
- **Test:** Subagent `research` có `speculative.hits > 0`; `validate_tool_arguments` chạy 1×/call; `read` `limit=20` trên file 10 MiB đọc `<= 128 KiB`; `find` song song walk 1 lần; `session_search` append 1 turn không rebuild `frozen_corpus` và khớp full scan.

---

### 6.10. PR-10 — Parallel `coding` Subagents với `git worktree` Isolation
- **Crates:** `mehh-coding-agent`.
- **Thay đổi thiết kế:**
  - Module mới `crates/mehh-coding-agent/src/subagent/worktree.rs` với cleanup bất đồng bộ (`remove_worktree_async` chạy qua `spawn_blocking` + prune worktree mồ côi khi startup; `Drop` chỉ đánh dấu/best-effort không block Tokio worker, tuyệt đối không chạy `git reset --hard`/`git checkout .` lên repo gốc).
  - Mở rộng schema `SubagentTool`: tham số tùy chọn `isolation: "none" | "worktree"` (mặc định `"none"` giữ tuần tự an toàn).
  - **Vị trí worktree ngoài `.git/`:** đặt dưới thư mục tạm/sibling an toàn (ví dụ `<temp>/mehh-wt/<repo_hash>/<child_id>`, tránh đụng `PROTECTED_NAMES` tại `mehh-sandbox/src/prepare.rs:160`, IDE watcher/`git gc` và giới hạn `MAX_PATH` Windows).
  - Mọi lệnh `git` trong `worktree.rs` đều chạy kèm `NON_INTERACTIVE_ENV` + `-c core.fsmonitor=false -c core.hooksPath=/dev/null -c core.pager=cat --no-textconv --no-ext-diff` + timeout `10s`.
  - **Chống dirty/TOCTOU:** kiểm tra sạch (bao gồm cả untracked — KHÔNG truyền `-uno`) cả lúc tạo worktree lẫn **kiểm lại ngay dưới `coding_write_lock` trước khi áp patch**. Nếu repo gốc đang dirty -> fallback êm về `coding_write_lock` tuần tự.
  - Kết thúc & merge (do `apply_patch` tại `crates/mehh-tools/src/apply_patch/tool.rs:27-30` chỉ nhận `'*** Begin Patch'`):
    - Trước khi xuất patch, chạy `git add -N .` **bên trong riêng worktree cô lập** (tôn trọng `.gitignore`) để `git diff --binary --no-textconv --no-ext-diff HEAD` bắt trọn cả file mới.
    - **Validate patch fail-closed trước khi áp:** nếu diff `> 2 MiB` (bị cắt cụt) -> **hủy merge** và trả đường dẫn artifact; từ chối nếu patch chứa mode `120000` (symlink), đường dẫn thoát (`..`), hoặc chạm protected paths (`.mehh/`, `.gitattributes`, `.gitmodules`, `.github/workflows/`, `.env*`).
    - Áp sạch không đụng index gốc: chạy `git apply --check` rồi `git apply` (working tree only — **KHÔNG chạy `git apply --3way` lên index gốc của user**, tránh làm bẩn index bằng entry staged/`UU` và tránh chèn conflict marker vào file gốc!). Nếu `--check` fail -> giữ nguyên 100% working tree & index gốc, lưu patch tạm (có TTL) và trả `structured_content` liệt kê file xung đột để parent xử lý (hoặc thử 3-way trong scratch index/worktree riêng nếu nâng cấp sau).
  - Ghi chú: cập nhật `anti_drift_guardrails` & `wiring_manifest.json` đồng bộ nếu thêm field vào `SubagentTool`.
- **Test:** 2 `coding` subagent song song sửa 2 file khác nhau trên repo git tạm không xung đột; patch xung đột giữ nguyên working tree + index gốc; patch có symlink `120000`/`.gitattributes`/`.mehh/`/`> 2 MiB` bị chặn fail-closed; child bị cancel/timeout tự dọn worktree không treo Tokio; repo có file untracked/dirty fallback tuần tự sạch.

---

### 6.11. PR-11 — `mehh-mcp` Streamable HTTP An Toàn & Đồng Bộ SSRF `mehh-search`
- **Crates:** `mehh-ai`, `mehh-mcp`, `mehh-search`, `mehh-tools`, `mehh-coding-agent`.
- **Thay đổi thiết kế:**
  - **Promote shared helpers ở `mehh-ai` (cập nhật `.agents/rules/mehh-ai.md` đồng bộ):** `http_safety.rs:663,692` (`is_always_blocked_transport_header`, thêm sibling `insert_custom_headers_protected_with_extra` để không phá caller hiện hữu của `insert_custom_headers_protected`, với danh sách MCP `extra_protected = ["accept", "content-type", "mcp-session-id", "mcp-protocol-version", "last-event-id", "authorization", "x-api-key", "cookie"]` giữ auth config ưu tiên), `retry.rs:251,482` (`redact_error_body_compact`, `read_body_bytes_bounded`, `BodyOverflowMode`, `MAX_ERROR_BODY_BYTES`); thêm `id: Option<String>` và `retry_ms: Option<u64>` trên `SseEvent` (`mehh-ai/src/sse.rs`, clamp `retry_ms` trong `[250, 30_000]` ms).
  - **Config & Override (`crates/mehh-mcp/src/config.rs`):** thêm `reqwest = { workspace = true }` vào `mehh-mcp/Cargo.toml` (cấm dựng client trực tiếp — bắt buộc qua `mehh_ai::http_safety::build_safe_http_client`). `McpServerConfig` thêm `url`, `headers`, `transport` (`Stdio | StreamableHttp`), `allow_loopback` (default `false`). Cấm đặt cả `command` và `url`; bắt buộc `https://` cho non-loopback; validate bằng `normalize_and_validate_http_url`; cấm `.mehh/mcp.json` nâng `allow_loopback` hoặc sửa `url`/`headers`/`enabled` của global server có **sensitive header** (`authorization`, `x-api-key`, `cookie`, `proxy-authorization`, hoặc khớp `is_secret_env_entry`).
  - Khi `allow_loopback: true` gặp `NetworkMode::Allowlist`, vẫn yêu cầu loopback host nằm tường minh trong `allowed_domains` (fail-closed, không tự bypass allowlist).
  - **`McpTransport` & `StreamableHttpTransport` (`transport.rs`, `client.rs`):**
    - Thêm default method `async fn on_initialized(&self, _protocol_version: &str) -> anyhow::Result<()> { Ok(()) }`, gọi sau khi lưu `server_protocol_version` và trước `notifications/initialized`.
    - `POST /mcp` không giữ lock ngang qua SSE body (tránh deadlock `roots/list` đảo chiều!); xử lý `202`, `200` JSON (bounded 16 MiB), `200` SSE (`mehh_ai::SseParser`), `404` session hết hạn (xóa `Mcp-Session-Id` và **trả lỗi đóng transport để `McpManager` reconnect đúng 1 lần sạch**, không lặp vô hạn trong transport), `3xx` reject fail-closed (`Policy::none()`).
    - Optional standalone `GET /mcp` SSE (`Last-Event-ID`, `retry_ms` clamped `[250, 30_000]` ms), `405` dừng êm; `close()` gửi `DELETE /mcp` timeout `2s`.
    - Trước **mọi** request (`POST`/`GET`/`DELETE`), gọi cả `check_url_host_policy` và `mehh_sandbox::check_host_network_policy`.
    - Truyền `sandbox_explicit_network_off: Option<Arc<AtomicBool>>` vào `McpManager` & `McpReconnectPlan`; `!trusted` hoặc `--sandbox-net off` chặn mọi remote HTTP MCP; `/sandbox` siết `allowed_domains` evict kết nối vi phạm.
  - **Đồng bộ SSRF `mehh-search` (`fetch/direct.rs:150-171,207-247`, `aggregator.rs:425`, `research/planner.rs:32`, `crates/mehh-ai/src/http_safety.rs:83-106`):**
    - `is_global_v6`: chặn ISATAP (`*:0000:5efe::/96`), 6to4 (`2002::/16`), NAT64 (`64:ff9b::/96`) để khớp nghiêm ngặt với `mehh-ai/src/http_safety.rs:254-266,1177` (cập nhật `direct/tests.rs:256-257`; đánh đổi đã ghi rõ: chặn kết nối tới host chỉ có NAT64).
    - `PublicResolver`: fail-closed toàn bộ resolution nếu bất kỳ bản ghi DNS nào không global (chống DNS rebinding hỗn hợp; đánh đổi đã ghi rõ: thay thế hành vi lọc split-horizon DNS/CGNAT cũ ở `direct.rs:207-211`).
    - Gắn `.no_proxy()` + `PublicResolver` cho `LLMClient` và lazy `embed_client`.
    - **Giữ nguyên `.trim_end_matches('.')` trong `crates/mehh-ai/src/http_safety.rs:83-87` (`clean_host`)** để `is_always_blocked_hostname` (`99`) và `is_loopback_host` (`106`) tiếp tục chặn `"metadata.google.internal.."` và `"localhost.."`. Kiểm tra và **từ chối multi-trailing-dot / double-dot** riêng tại `normalize_and_validate_http_url` và allowlist matching.
- **Test:** Full Streamable HTTP lifecycle trên mock server loopback (`initialize` -> `Mcp-Session-Id` -> `MCP-Protocol-Version` -> `POST` JSON/SSE + `roots/list` ngược -> `GET 405` -> `404` -> `DELETE` -> `3xx` reject -> blocked headers); project override secret server bị chặn; `mehh-search` chặn ISATAP/6to4/NAT64 và mixed DNS.

---

### 6.12. PR-12 — TUI Bounded Memory, Viewport Virtualization & Input Latency
- **Crates:** `mehh-tui`, `mehh-interactive`.
- **Thay đổi thiết kế:**
  - Cap `ToolCall::output_preview` mỗi dòng `512 B` UTF-8 safe (`signals.rs:368,483`); chỉ lưu 24 dòng đầu + `diff_total_lines` cho `ToolCall::diff` trên UI state.
  - Đổi `transcript_cache` thành LRU cap `64` items; virtualize `render_transcript_segments` duyệt ngược từ đáy khi `scroll_offset == 0` dừng tại `viewport_height + overscan`.
  - Tách repaint streaming `33 ms` (~30 FPS khi `stream_dirty == true`) khỏi `spinner_tick = 80 ms` (chỉ tick khi có spinner/timer đang hiển thị).
  - Bỏ qua `PasteBurst` trên Unix/macOS khi `EnableBracketedPaste` thành công (giữ riêng cho Windows ConPTY hoặc khi đặt `MEHH_PASTE_BURST=1`).
  - Fix `ansi.rs:357`: kiểm tra bằng `unicode_segmentation::GraphemeCursor` (đã có sẵn trong workspace) hoặc phủ đủ combining marks, ZWJ, variation selectors, skin-tone modifiers (`U+1F3FB..=U+1F3FF`), regional indicator pairs, keycap `U+20E3` và tag sequences (`U+E0020..=U+E007F`), loại trừ các ký tự box-drawing độc lập như scrollbar `┃`/`│` để không fallback `strip_ansi`.
  - Gộp slice + pad scrollbar trong `render.rs:1110-1145` thành 1 lần cấp phát; gọi `terminal.size()` 1 lần/frame.
  - `editor.rs`: `Vec::splice` thay vòng `insert`; prune `Editor::pastes` khi `Ctrl+C`/xóa chip; thêm `editor.ends_with_whitespace()`; cap `editor.history` trên `alt+enter`; cache `visual_wrap_chunks` theo `(line_rev, width)`.
  - `SelectList` (`basic.rs`): tính `max_label_width` trên lát cắt hiển thị `[start..end]` và mượn `&[usize]` thay vì clone `Vec<usize>`.
- **Test:** `visible_width` trên dòng emoji + scrollbar màu không alloc; cap `512 B` preview & `24` dòng diff; LRU cache `<= 64`; `Editor::pastes` sạch sau `Ctrl+C`; `ui_hotkeys_advertised_in_help_have_handlers_in_events`.

---

### 6.13. PR-13 — Verification & Post-Edit Precision Polish
- **Crates:** `mehh-execpolicy`, `mehh-coding-agent`.
- **Thay đổi thiết kế:**
  - Mở rộng `classify_verification` hỗ trợ `cargo nextest run`, `pnpm test`, `yarn test`, `bun test`, `vitest run`, `jest`, `dotnet test`, `ctest`, `mvn test`, Windows `\`, và filter trích dẫn lành tính (`pytest -k "foo"`, `cargo test "bar"` không metachar); giữ nguyên loại trừ trong `is_verification_probe_word`.
  - L1 flush error tại `finish_turn` (`post_edit_check.rs`, `prompt.rs:762-782`): trả `Some(UserMessage)` (tối đa 1 lần/turn) để LLM tự sửa ngay thay vì chỉ in stderr sau khi đã dừng.
  - `verification_state.rs:610-633`: bỏ qua `snapshot_dirty_code_files` cho lệnh shell đạt `SafeReadOnly` (giảm spawn `git status` + chống false-dirty khi timeout).
  - `post_edit_check.rs`: bỏ qua dấu nháy đơn JSX text (`<p>Don't click</p>`) ở L0 `JsTs`; thêm `.mts`/`.cts`; dùng 1 `GOCACHE` ổn định theo session (`post_edit_check.rs:1474-1508`) **kèm cleanup rõ ràng khi session drop và giữ phạm vi `extra_writable_roots`**.
  - Trong bản build thường (không đặt `MEHH_BENCH_VARIANT`): **bật mặc định** `verification_gate` và `semantic_anti_loop` cho `HarnessProfile::Guided` (cho phép tắt **CHỈ ở global `Settings` / CLI flag — tuyệt đối cấm project `.mehh/settings.json` tắt** để bảo toàn fail-closed verification authority; giữ `Minimal` tắt mặc định, giữ `handoff_sync_enabled` nguyên hiện trạng). Khi `MEHH_BENCH_VARIANT` **có** đặt lúc compile-time (bao gồm `mehh_tools::bundle_mechanism_selected("loop" | "verify")`), nó ghi đè nghiêm ngặt để bảo toàn thí nghiệm A/B. Cập nhật `anti_drift_guardrails.rs:3142-3161` để khóa đúng bất biến hai tầng này.
- **Test:** Runner mới được nhận diện, probe flags (`-c`, `-list`, `--collect-only`) vẫn bị loại; JSX apostrophe pass L0; L1 flush inject message sửa lỗi đúng 1 lần; lệnh `SafeReadOnly` không gọi `git status`.

---

## 7. Ma trận Tính năng (Làm ngay / Hoãn / Cố tình không làm)

| Hạng mục | Quyết định | Lý do |
|---|---|---|
| `git worktree` isolation cho `coding` subagent (PR-10) | **Làm (Phase 3)** | ROI rất cao, 0 crate mới, mở khóa song song hóa an toàn |
| `mehh-mcp` Streamable HTTP an toàn (PR-11) | **Làm (Phase 3)** | Tái dùng `reqwest` + `http_safety` + `SseParser` sẵn có |
| `ProviderCircuitBreaker` + cross-provider failover (PR-08) | **Làm (Phase 2)** | Chặn retry storm 64 req và cứu lỗi `429`/`529` trên parent |
| `NON_INTERACTIVE_ENV` (PR-02) | **Làm (Phase 1)** | ~40 LOC, chặn lớp lỗi treo 120s do pager/TTY |
| `CatastrophicGuard` + `classify_readonly_pipeline` (PR-04) | **Làm (Phase 1)** | Vừa giảm false-prompt vừa chặn lệnh hủy diệt trong `Auto` |
| 2-tier BM25 `session_search` overlay (PR-09) | **Làm (Phase 2)** | Không cần DB ngoài, xóa rebuild 64 file sau mỗi turn |
| Keyword syntax highlighter nhẹ cho TUI | **Hoãn** | Chỉ cân nhắc sau khi PR-03/PR-12 ổn định p95 < 8 ms |
| Terminal scroll-region `DECSTBM` | **Hoãn** | Rủi ro dị biệt ConPTY/tmux/Apple Terminal; `?2026h` + virtualization đủ dùng |
| SQLite (`rusqlite`) cho search/audit | **Không làm** | Phình binary/C build + `unsafe` FFI cho corpus chỉ ~16 MiB |
| JS/WASM runtime (`QuickJS`/`Wasmtime`) | **Không làm** | Phình binary +10–30 MiB, trái invariant; dùng MCP |
| Daemon server (`mehhd`) thường trực | **Không làm** | Phức tạp lifecycle/permissions; lazy-init đủ hạ cold-start |
| Bật mặc định `AutoModeClassifier` (LLM phụ) | **Không làm** | Tốn RTT & token mỗi tool call; giữ opt-in |

---

## 8. Lộ trình Triển khai & Definition of Done

### Thứ tự PR theo Pha
- **Phase 1 (Instrumentation & Quick High-Impact Wins):** `PR-01` (baseline + `peak_rss_mb`) → `PR-02` (`ProxyPool` + `SandboxPlan` + `NON_INTERACTIVE_ENV`) → `PR-03` (TUI streaming $O(\Delta)$) → `PR-04` (`Auto` guard + read-only `execpolicy`).
- **Phase 2 (Cold-start, Token/Cache, Reliability & Throughput):** `PR-05` (lazy-init + cắt `>1.7 MiB` `mehh-search`) → `PR-06` (hybrid BPE/EMA + prompt cache stability) → `PR-07` (tool output trimming) → `PR-08` (reliability + circuit breaker + sequential `coding` lock) → `PR-09` (subagent speculation + tool I/O + 2-tier `session_search`).
- **Phase 3 (Parallelism, Remote MCP, TUI Memory & Verification Polish):** `PR-10` (`git worktree` isolation) → `PR-11` (Streamable HTTP MCP + SSRF sync) → `PR-12` (TUI LRU/virtualization + `PasteBurst` + editor polish) → `PR-13` (verification + L0/L1 precision).

### Definition of Done (mỗi PR & toàn chương trình)
1. **Test xanh theo lô 1–2 crates:** `cargo check -p <c>`, `cargo clippy --no-deps -p <c> --all-targets -- -D warnings`, `cargo test -p <c> --lib|--test <f>` (dùng `--bin mehh` cho `mehh-cli`).
2. **Guardrails độc lập xanh 100%:** `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts` (cập nhật `.agents/wiring_manifest.json` nếu thêm file vào family/registry).
3. **Contract locks:** `tools/bench/harbor_agent.py::validate_sidecar` pass; `Stop -> ToolUse` (trừ `saw_stop_sequence`), `has_overflowed()`, 4 tool pools, và fail-closed governance được giữ nguyên.
4. **Bằng chứng Trước/Sau:** Mỗi PR kèm bảng đo trước/sau từ đúng bộ lệnh ở Mục 6.1, xác nhận không có hồi quy chéo giữa các trục.

---

## 9. Ghi chú quyết định (Author Calls vs. Open for Builder)

### 9.1. Quyết định do tác giả spec đặt sẵn (người dùng kiểm tra khi duyệt)
1. **Chọn Phương án B (3 pha PR-01 → PR-13)** nhắm thẳng nền `beeb728`, bỏ qua các tiểu mục SP1–SP6 đã hạ cánh.
2. **Giữ mặc định `N#xx|` của `ReadTool`** để bảo toàn tương thích `EditTool` `startAnchor`/`endAnchor` (chỉ thêm `anchors: false` cho nhu cầu thuần đọc).
3. **Đặt `process_peak_rss_mb()` trong `crates/mehh-sandbox/src/process_metrics.rs`** và re-export qua `mehh-coding-agent` (tránh thêm `mehh-sandbox` vào `mehh-cli` và tránh sửa allowlist `unsafe`).
4. **Tái dùng `mehh_search::budget::count_tokens(Cl100kBase)` qua `mehh-tools`**; feature-gate `vocab-o200k_base` (giữ variant enum với API fallible `try_*`, không panic) và `external-bangs` tắt mặc định; đặt `brotli` và `rustls-tls-native-roots` sau optional feature opt-in (đánh đổi ghi rõ tại §6.5); giữ `#[cfg(feature = "...")]` trên test phụ thuộc.
5. **Parent error rescue (PR-08) chỉ chuyển trong phạm vi `LeadWorkerManager` đã cấu hình** (không tự nhảy sang provider ngoài cấu hình vì billing/data residency).
6. **Persist `<recent_files>` 1 lần post-compaction dạng `CustomMessage` & replay `active_entries` cho `ContextEdit` delta** (có biên `Compaction`/đổi model, không đổi JSONL schema hay wire type của `mehh-ai`).
7. **Đồng bộ strict SSRF trong `mehh-search` (chặn ISATAP/6to4/NAT64 & mixed DNS fail-closed)** để khớp `mehh-ai/src/http_safety.rs` (cập nhật `direct/tests.rs:256-257`; đánh đổi split-horizon DNS/NAT64 ghi rõ tại §6.11).
8. **MCP override lock theo sensitive headers & `allow_loopback` không tự bypass `NetworkMode::Allowlist`.**
9. **Chưa bật mặc định `AutoModeClassifier`**; dùng `CatastrophicGuard` deterministic (< 0.1 ms, 0 token).

### 9.2. Để lại cho builder (chi tiết triển khai nhỏ, không đổi kiến trúc)
- Kích thước cụ thể của các ring buffer đo lường (`256` vs `512` mẫu) và thứ tự field trong JSON sidecar additive.
- Tên hàm helper nội bộ và cấu trúc submodule trong `token_estimator.rs`, `circuit_breaker.rs`, `worktree.rs`, `process_metrics.rs`.
- Chi tiết cắt chuỗi UTF-8 safe cho `output_preview` (`512 B`) và format snippet `<= 20` dòng của `edit`/`apply_patch`.
- Kiểm chứng chính xác với bộ integration tests piped stdin hiện có xem `FIRST_READ_IDLE_WINDOW` hạ từ `500 ms` xuống `50 ms` có ảnh hưởng test nào không; nếu có thì giữ ngưỡng an toàn + cung cấp `--no-stdin`.

### 9.3. Quyết định đã tự chốt theo ủy quyền của người dùng (ưu tiên tiện lợi + fail-closed)
*(Người dùng ủy quyền: chọn phương án tiện nhất cho người dùng — ngày 2026-12-27)*
1. **PR-04 (`--approve` khi `!trusted` & `CatastrophicGuard`):** (a) Giữ `--approve` ở `Auto` (vẫn không load `.mehh/` cục bộ khi `!trusted`) để không phá headless `-p --approve`, nhưng luôn được `CatastrophicGuard` + exfil guard bảo vệ; (b) `CatastrophicGuard` + exfil guard chạy ở Priority 1 ghi đè cả rule `Allow` rộng (trả `RequireApproval`).
2. **PR-10 (`git worktree` merge contract):** Repo gốc dirty (kể cả untracked) -> tự fallback tuần tự `coding_write_lock` (và re-check dưới lock trước khi apply); trên repo sạch -> `git add -N .` trong worktree cô lập (đặt ngoài `.git/`), harden git flags, validate diff `<= 2 MiB`/không mode `120000`/không protected path, rồi chạy `git apply --check` + `git apply` (working-tree only, không dùng `--3way` trên index gốc).
3. **PR-13 (`verification_gate`/`semantic_anti_loop` ngoài `MEHH_BENCH_VARIANT`):** Bật mặc định cho `HarnessProfile::Guided` (tắt được CHỈ ở global `Settings`/CLI, cấm project `.mehh/settings.json` tắt; giữ `Minimal` tắt mặc định; giữ `MEHH_BENCH_VARIANT` + `bundle_mechanism_selected` ghi đè khi đặt lúc compile cho A/B), và cập nhật `anti_drift_guardrails.rs:3142-3161` khóa bất biến hai tầng này.
4. **PR-06 (`Core4WithDeferred` với MCP):** Giữ `Full`/`Guided` expose eager `< 10` MCP tools (không tốn bước tìm kiếm cho user ít tool; `agent_session/tests/tools.rs:151-210` & `lib.rs:513,542` giữ nguyên), còn `Core4WithDeferred`/`Minimal` defer **toàn bộ** `mcp__*` + 3 resource tools (thêm test mới với `faux_frontier_model()`/`Minimal` đồng bộ 4 tool pools).
