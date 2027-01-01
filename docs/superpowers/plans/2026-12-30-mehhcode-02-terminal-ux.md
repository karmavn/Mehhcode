# Mehhcode 02 · Terminal và UX Implementation Plan

> **Trạng thái:** Xem [2026-12-30-mehhcode-status.md](2026-12-30-mehhcode-status.md) để biết tiến độ triển khai và kiểm chứng mới nhất.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Cho người dùng xem, chuyển hướng hoặc dừng đúng việc mà vẫn giữ được bản nháp và quyền kiểm soát terminal.

**Architecture:** B1–B3 hoạt động độc lập với model. TUI đọc các sự kiện và trạng thái của phiên hiện tại. Chỉ B4 kéo dài vòng đời process qua một lần gọi tool, mặc định tắt.

**Tech Stack:** Rust, Tokio, CancellationToken, mehh-tui, mehh-interactive, mehh-agent, mehh-coding-agent, mehh-tools, mehh-sandbox.

**Spec:** [Kế hoạch cải tiến toàn diện harness](../specs/2026-12-30-mehhcode-harness-roadmap.md)

## Global Constraints

- Giữ [SCOPE.md](../../../SCOPE.md) và [AGENTS.md](../../../AGENTS.md). Không thay dependency, không đụng thay đổi của phiên khác. Mỗi mục là một thay đổi độc lập. Ký hiệu `crate/tệp` bên dưới tương ứng `crates/mehh-crate/src/tệp`, các đường dẫn bắt đầu bằng `crates/` hoặc `tools/` tính từ gốc.
- Chạy test mới trước và sau từng thay đổi, xác nhận đúng tên test đã chạy, đỏ đúng nguyên nhân rồi xanh. Grep toàn bộ caller khi đổi kiểu, policy hoặc wire format. Các biểu thức assert mô tả dữ liệu của fixture trong từng bước. Những lệnh có tên test mới chỉ dùng sau bước viết test. `running 0 tests` hoặc chỉ test cũ khớp bộ lọc đều chưa chứng minh đã tái hiện. Tên hàm mới là giao diện đề xuất.
- Mỗi crate sửa phải qua `cargo check -p <crate>`, `cargo clippy --no-deps -p <crate>` và `cargo test -p <crate> --lib`. Dùng thêm `cargo test -p mehh-cli --bin mehh` cho CLI. Mỗi lượt tối đa 2 crate, 180 giây, debug. Test thay đổi HOME, USERPROFILE, HOMEDRIVE, HOMEPATH hoặc biến provider phải dùng ENV_MUTEX/ENV_LOCK.
- Chốt mỗi mục bằng `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts`. Đồng bộ `eager_builtin_source`, `deferred_builtin_tools`, `tools` và `deferred_catalog` khi thay đổi tool. Giữ `Stop -> ToolUse` trừ `saw_stop_sequence`, SSE dùng `insert_custom_headers_protected`, kiểm tra `has_overflowed()` trước `replace`.
- Soát diff và chỉ commit file/hunk của mục khi triển khai. Không chạy benchmark trả phí trong các bước offline. Không đưa khóa, prompt, mã nguồn hay output thô vào số đo.

## Review Focus

- B1 · Tool ID trùng sau khi đổi phiên và sự kiện đến muộn không làm sống lại việc cũ.
- B2 · Hai tin nhắn giống nhau, một trong hai đã được lấy ra, phải hủy đúng tin còn chờ.
- B2 · Phím hoặc paste đến lúc mở hộp xin quyền không được vô tình phê duyệt hay làm mất bản nháp.
- B3 · Tác vụ bị dừng có log dài hoặc chứa mã điều khiển vẫn trả một kết quả kết thúc an toàn.
- B4 · Shell cha thoát trong khi tiến trình con giữ ống output, hoặc người dùng đóng terminal, phải thu hồi tài nguyên.

---

## B1 · Bảng công việc trực tiếp ở cả trạng thái bận

**Tệp** · `interactive/state.rs`, `interactive/render.rs`, `interactive/render/dock.rs`, `interactive/events/mod.rs`, `interactive/events/input.rs`, `interactive/events/signals.rs`, `interactive/commands/mod.rs`, `interactive/tests/events.rs`, `interactive/tests/render.rs`. Thêm `interactive/events/tasks.rs` ở nơi phát sự kiện, `tui/keys.rs` để đăng ký phím và `interactive/tests/state.rs` cho ca đo nhập.

**Giao diện** · `/jobs` mở selector. `JobKey { generation: u64, id: String }`, `JobRow { key: JobKey, label: String, elapsed_ms: u64, status: String }`. `job_rows(state: &InteractiveState, session: &AgentSession) -> Vec<JobRow>` dựng từ tool đang hoạt động và `session.subagent_control().list()`. Tách namespace ID thành `shell/<id>` và `agent/<id>`. Dòng shell lấy từ sự kiện, dòng agent con lấy từ control của session, không hiển thị thêm dòng wrapper subagent. Không dùng thứ tự từ HashMap làm định danh. Giữ lựa chọn theo key qua refresh. Trước B3 shell chỉ hiển thị theo ID lần gọi của lượt hiện tại. Từ B3 dùng ID do `ShellJobs` sinh, giữ mapping chỉ trong phiên.

- [ ] Viết `jobs_busy_opens_without_model_request`. Trong phiên có hai agent con, gửi `/jobs` rồi cập nhật đến muộn từ phiên cũ. `assert_eq!(rows.len(), 2)`, `assert_eq!(session.pending_steering_count(), 0)`, `assert_eq!(draft_after, draft_before)`. Kiểm tra `/follow-up /jobs` và `/login` vẫn bị chặn khi bận.
- [ ] Chạy `cargo test -p mehh-interactive --lib jobs_`. Xác nhận `queue_busy_submission` hiện chặn lệnh tích hợp khác `/follow-up`.
- [ ] Xử lý cục bộ đúng lệnh `/jobs` từ dòng nhập trực tiếp trước bộ chặn busy. Đưa vào autocomplete và help, không diễn giải prompt, paste, alias hay tool output thành lệnh điều khiển. Giữ selector phê duyệt ở ưu tiên cao nhất. Có phím mở bảng từ bản nháp qua keybindings sau khi kiểm tra xung đột. Kiểm tra riêng hai nhánh Enter và gửi follow-up trong `events/mod.rs`. Khi thêm phím, cập nhật `TuiAction`, `ALL_TUI_ACTIONS`, bảng ánh xạ, giới hạn bitmask và `/hotkeys`.
- [ ] [AgentSignal::Event](../../../crates/mehh-interactive/src/events/signals.rs#L572) hiện không mang generation. Gắn mã phiên và lượt ngay khi tạo callback ở [start_turn_inner](../../../crates/mehh-interactive/src/events/tasks.rs#L1086) và continuation. Kiểm tra cả Event, Finished và Failed tại nơi nhận trước khi thay đổi UI. Không gán mã phiên hiện tại cho sự kiện cũ lúc nhận. Giữ nguyên wire `AgentEvent`. Tách tác vụ nền theo phiên ở B4 khỏi lifetime của lượt.
- [ ] Dùng `ToolExecutionStart/Update/End`, thời gian tăng đơn điệu của shell, elapsed_ms có sẵn của agent con và generation của phiên. Enter mở chi tiết, Esc quay về bản nháp, `s` gửi steering riêng qua `SubagentControl::steer`, `x` hỏi xác nhận rồi gọi `kill` với ID đã chọn. Trong khi chờ dừng, không coi việc gỡ handle là bằng chứng process đã thoát. Nếu ID đã kết thúc thì báo và refresh. Chỉ cho xem shell tới khi B3 sẵn sàng.
- [ ] Thêm `jobs_render_priority_and_width` ở 40×12, 80×24, 100×30 và 160×40. Kiểm tra đường dẫn Unicode, chữ ghép tiếng Việt, không tràn cột và không che approval. Chạy lại test, đo như cuối tài liệu. Commit `feat: inspect and steer live work from the terminal`.

## B2 · Quản lý tin chờ và từ chối kèm chỉ dẫn

**Tệp** · `agent/types.rs`, `agent/agent.rs`, `agent/agent_loop/tests.rs`, `coding-agent/agent_session/mod.rs`, `coding-agent/agent_session/prompt.rs`, `coding-agent/subagent_control.rs`, `coding-agent/subagent/runner.rs`, `interactive/events/input.rs`, `interactive/events/mod.rs`, `interactive/state.rs`, `interactive/commands/mod.rs`, `interactive/render/dock.rs`, `interactive/tests/events.rs`, `agent/agent_loop.rs` (kể cả `AgentLoopConfig`). Tìm toàn bộ `steering_queue|follow_up_queue` trước khi đổi kiểu chung. Cập nhật thêm `coding-agent/subagent/mod.rs` và mọi test dựng trực tiếp `VecDeque<Message>` cho hàng đợi.

**Giao diện** · `QueuedMessage { id: u64, message: Message }` chỉ trong RAM, ID tăng đơn điệu không tái sử dụng. `QueueKind::Steering | FollowUp`. `AgentSession::cancel_pending(&self, kind: QueueKind, id: u64) -> bool` xóa bằng ID dưới chính khóa dùng để lấy tin. Đường đưa vào provider tiếp tục trả `Message`.

- [ ] Viết `queue_duplicate_atomic_cancel`. Hai tin giống nhau và cùng timestamp nhận ID khác nhau. Khi loop đã lấy tin đầu, `assert!(!cancel_first)`, `assert!(cancel_second)`, `assert_eq!(delivered.len(), 1)`. Thêm trường hợp attachment, compact, đổi phiên, queue trống và hai thao tác hủy. Hủy trước khi loop nhận, hủy trong khoảng giữa drain và phát, khôi phục sau khi lượt bị hủy, thử cả `QueueMode::All` và `OneAtATime`. ID phải giữ nguyên nếu tin được trả lại hàng.
- [ ] Chạy `cargo test -p mehh-agent --lib queue_` và `cargo test -p mehh-interactive --lib queue_`. Xác nhận thiếu hủy theo ID. Viết `queue_deny_with_guidance_is_not_approval` kiểm tra `assert_eq!((approvals, denials, steers), (0, 1, 1))`.
- [ ] Giữ ID xuyên suốt [drain_queue và restore_pending_messages](../../../crates/mehh-agent/src/agent_loop.rs#L225). Cập nhật `PendingSource` để giữ ID khi mục đang chờ giao. Chỉ tin còn nằm trong queue mới hủy được. Nếu loop hoàn trả mục chưa gửi, đưa về đầu đúng hàng theo thứ tự ban đầu và giữ ID. Không hoàn trả `HarnessGate` như input người dùng.
- [ ] Cho `/queue` dùng cùng bộ phân luồng cục bộ B1. Tách nhãn “ở điểm dừng kế tiếp” và “sau lượt”, hiển thị preview đã lọc tối đa 80 cột và số attachment. Không dùng timestamp, nội dung hoặc vị trí dòng làm ID. Preview lấy từ nhãn đã lọc trước [mở rộng @file và ảnh](../../../crates/mehh-interactive/src/events/input.rs#L1574), không đọc lại nội dung mở rộng. Xóa sạch khi đổi phiên, không lưu hàng đợi lên đĩa.
- [ ] Thêm lựa chọn từ chối kèm hướng dẫn. Gửi deny đúng một lần, không lưu rule, chỉ gửi chỉ dẫn không rỗng khi người dùng xác nhận. Đóng hộp nhập không tự gửi text. Dùng lại kiểm tra tin nhạy cảm, chống paste tự gửi, bảo toàn con trỏ và bản nháp. Trong giai đoạn TUI đã mở nhưng MCP startup còn chờ, dùng lại `pending_startup_prompt`. Kiểm tra chỉ gửi một lần sau khi sẵn sàng. Khởi động giao diện trước khi bootstrap provider là việc riêng ngoài B2.
- [ ] Chạy lại test kể cả `cargo test -p mehh-coding-agent --lib queue` và `cargo test -p mehh-interactive --lib approval`. Kiểm tra ID nội bộ không vào JSONL hoặc wire. Commit `feat: cancel queued input by identity and steer after denial`.

## B3 · Xem log và dừng một shell ở foreground

**Tệp** · Tạo `tools/shell_jobs.rs`. Sửa `tools/lib.rs`, `tools/bash.rs`, `tools/powershell.rs`, `tools/core/shell.rs`, `coding-agent/agent_session/mod.rs`, `coding-agent/agent_session/tools.rs`, `interactive/events/signals.rs`, `interactive/events/input.rs` và `interactive/tests/events.rs`. Test dọn cây ở `tools/core/shell.rs`, tận dụng `sandbox/process_tree.rs`. Khi thêm trường `ToolRuntimeOptions`, cập nhật đồng bộ `crates/mehh-cli/tests/anti_drift_guardrails.rs` như A2. Nếu hai nhánh ghép ngược thứ tự, giữ đủ cả hai trường.

**Giao diện** · `ShellJobs` thuộc từng phiên, truyền qua `ToolRuntimeOptions`. `ShellJobs::stop(&self, id: u64) -> bool` chỉ hủy token con. `ShellJobs::tail(&self, id: u64) -> Option<String>` trả tối đa 16 KiB văn bản đã xử lý. Dùng ID nội bộ tăng dần, liên kết với lần gọi tool và chủ sở hữu, không nhận PID từ model.

- [ ] Viết `shell_job_stop_is_local_and_terminal_once` với hai lệnh giả độc lập, một đang stream. `assert_eq!(terminal_events_for_stopped, 1)`, `assert!(!parent.is_cancelled())`, `assert!(other_running)`. Bao phủ timeout trùng hủy, dừng hai lần, ID lạ và hủy cả lượt.
- [ ] Chạy `cargo test -p mehh-tools --lib shell_job_`. Xác nhận bash hiện bỏ `_tool_call_id` và chưa có hủy riêng theo việc. Thêm `shell_job_tail_is_bounded_and_sanitized` với UTF-8 và escape sequence bị chia qua hai chunk, OSC 52, log dài và giá trị bí mật giả.
- [ ] Truyền ID từ cả hai shell vào đường dùng chung. Cấp token con từ token của lượt sau bước cấp quyền, đăng ký trước khi chạy và gỡ ở mọi đường thoát bằng guard. Không đổi timeout, sandbox, giới hạn output hoặc spill. Không lưu log thô lần hai. Nếu không bảo đảm lọc được preview, chỉ báo loại hoạt động, không hiện log. Cấp `ShellJobs` cho shell TUI của agent chính. Trong [build_subagent_tool](../../../crates/mehh-coding-agent/src/agent_session/tools.rs#L409), đặt `child_opts.shell_jobs = None` như spill. Rà cả đường [CLI dựng bộ công cụ con](../../../crates/mehh-cli/src/main.rs#L143), tool deferred, reload và `rotate_spill_registry`. B1 dừng agent con qua control, không dùng ID shell của cha.
- [ ] Bật Enter xem log, `x` dừng sau xác nhận trong B1. Tiến độ có thể cập nhật sớm, kết quả hủy là lỗi có kiểu và chỉ phát một lần. Sau khi hủy, UI hiện trạng thái đang dừng tới lúc đã thu hồi process. Giữ phím ngắt toàn lượt hiện có. Tách hai đường hiển thị. Tiến độ từ `ToolExecutionUpdate` có thể là preview tích lũy, không nối lặp. Tail lấy từ ring buffer đã lọc bên trong runner, giữ biên UTF-8 và trạng thái escape giữa chunk, tránh đưa raw chunk vào TUI.
- [ ] Chạy lại test, `cargo test -p mehh-tools --lib windows_process_tree` trên Windows, `cargo test -p mehh-tools --lib shell_job_` với ca con giữ pipe trên Unix và `cargo test -p mehh-interactive --lib jobs_`. Xác nhận test theo nền tảng thực sự chạy trên Windows và Unix. Commit `feat: stop a single foreground shell and inspect bounded output`.

## B4 · Chuyển lệnh dài sang nền có kiểm soát

**Tệp** · Dùng các tệp B3 cùng `coding-agent/tool_inspection.rs`, `coding-agent/verification_state.rs`, `interactive/events/mod.rs`, `interactive/state.rs`, `interactive/commands/mod.rs`, `interactive/tests/commands.rs`, `README.md`. Rà các đường tạo, nhập, chuyển và kết thúc phiên ở `interactive/events/input.rs`, `interactive/events/signals.rs`, `coding-agent/agent_session/mod.rs`. Đối chiếu `sandbox/policy.rs` và `sandbox/backend/windows.rs`.

**Giao diện** · `ShellJobs::promote(&self, id: u64) -> Result<(), String>` chỉ được gọi từ TUI sau xác nhận. Trạng thái `Foreground → Background → Exited | TimedOut | Cancelled`. `ShellJobs::shutdown(&self)` là hàm async hủy và đợi dọn xong. Không thêm trường cho model tùy ý chạy nền.

- [ ] Viết `shell_job_promote_is_bounded_and_session_owned`. `assert_eq!(tool_result_count, 1)`, `assert_eq!(verified_passes, 0)` sau khi chuyển nền. Thử process con giữ pipe, mất tín hiệu kết thúc, dòng lệnh chưa duyệt, quyền thay đổi, thoát, đổi phiên, đổi project, giới hạn hai việc và timeout ban đầu. Kiểm tra ma trận ReadOnly × Active/Partial/Degraded, backend không có status, lệnh đã tự thoát, race giữa promote và cancel. Phải từ chối mọi trường hợp không chứng minh được cô lập.
- [ ] Chạy `cargo test -p mehh-tools --lib shell_job_promote`, xác nhận thiếu trạng thái. Thêm `jobs_promote_never_marks_check_passed` vào test interactive và verification.
- [ ] Trong `/jobs`, cho người dùng bật tính năng riêng cho phiên đáng tin và chọn `b` cho lệnh đủ điều kiện. Chỉ shell của agent chính, sandbox thực sự thực thi quyền chỉ đọc, đã duyệt và đang chạy. Không áp dụng cho child, print, chat hoặc backend không đảm bảo cô lập. Nếu môi trường không hỗ trợ thì giải thích và giữ foreground. Không dùng từ khóa trong lệnh để suy ra an toàn. Kiểm tra policy và trạng thái thực lúc spawn, không chỉ setting. [is_enforced()](../../../crates/mehh-sandbox/src/policy.rs#L305) bao gồm `SandboxStatus::Partial`. Chỉ chấp nhận ReadOnly với `SandboxStatus::Active` đã kiểm thử. [Windows restricted token](../../../crates/mehh-sandbox/src/backend/windows.rs#L2068) hiện trả Partial, nên Windows giữ foreground ở B4. Không hạ tiêu chuẩn hoặc đổi backend ngầm.
- [ ] Với shell đủ điều kiện, phiên sở hữu tác vụ ngay từ lúc spawn. Foreground chờ kết quả qua kênh. Promote chỉ đổi bên nhận và vòng đời hủy, không di chuyển future đang mượn stack. Giữ nguyên process guard, proxy, policy, deadline và giới hạn. Không khởi chạy lại. Tool trả một lần với `details.shellState="background"`. Loại trạng thái này khỏi cả `observe_in_cwd` lẫn nhánh `direct_pass` của `observe_after_tool_call`, vì một lệnh chưa kết thúc chưa có kết quả test. Khi xong chỉ cập nhật bảng việc. Giới hạn 2 tiến trình nền và 16 KiB/việc, giữ tối đa 10 mục đã kết thúc trong RAM. Hủy và đợi shutdown trước khi session ID thay đổi, khi thu hồi quyền và khi thoát. Dọn dự phòng khi drop. [finish_interactive_session_switch](../../../crates/mehh-interactive/src/commands/mod.rs#L2132) chạy sau khi đổi phiên nên không thể là điểm chặn duy nhất. Không khôi phục PID sau resume.
- [ ] Chạy lại kiểm tra B3, B4, `cargo test -p mehh-coding-agent --lib verification_state`. Chạy `cargo test -p mehh-interactive --lib jobs_promote`. Windows phải qua ca từ chối và giữ foreground. Unix cần ca thu hồi cả cây trên backend Active trước khi mở thử. Commit `feat: opt in to session-owned background shells`.

## Nghiệm thu UX

1. Chạy `cargo test -p mehh-interactive --lib cleanup_measure_frame_render -- --ignored --nocapture` ba lượt cùng máy, ghi trung vị các median, p95 từng lượt cho 10.000 dòng, 100×30. Mục tiêu hot ≤ 2 ms. Nếu cold tăng hơn 10% so với chạy đối chứng liền kề, đo lại chi phí dựng selector trước khi phát hành.
2. Thêm `jobs_input_under_stream` ở `interactive/tests/state.rs`. Phát 100 cập nhật/giây trong 10 giây với 30 lần gõ xen kẽ. Đo từ nhận phím tới frame đã phản ánh phím, mục tiêu p95 ≤ 50 ms và 0 lần mất ký tự. Tách báo cáo thời gian thật khỏi assertion logic để tránh test CI chập chờn. Đo riêng thời gian hủy từ lúc xác nhận tới khi process tree đã kết thúc. Với PID còn sống ghi thất bại, không thay bằng thời điểm nhận UI event.
3. Thử trên Windows Terminal và một terminal Unix với bản nháp có dấu, paste dài, hộp xin quyền bất chợt, hai agent và một shell. Người dùng phải xem lỗi, dừng đúng việc và quay lại bản nháp mà không gửi thêm prompt. So sánh log print JSON trước/sau khi tắt TUI, không phát sự kiện riêng của giao diện.
