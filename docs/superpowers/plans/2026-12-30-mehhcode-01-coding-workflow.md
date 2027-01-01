# Mehhcode 01 · Refactor và debug Implementation Plan

> **Trạng thái:** Xem [2026-12-30-mehhcode-status.md](2026-12-30-mehhcode-status.md) để biết tiến độ triển khai và kiểm chứng mới nhất.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bật thử workflow code trong bản thường và đưa một thay đổi liên crate đến trạng thái có thể xác minh rồi hoàn tác có kiểm soát.

**Architecture:** Quyết định tính năng ở AgentSession, truyền xuống tool, prompt và agent con. Giữ một vòng lặp, các kiểm tra quyền hiện tại và các biến thể benchmark riêng biệt.

**Tech Stack:** Rust, mehh-cli, mehh-agent, mehh-coding-agent, mehh-tools, mehh-interactive, FauxProvider.

**Spec:** [Kế hoạch cải tiến toàn diện harness](../specs/2026-12-30-mehhcode-harness-roadmap.md)

## Global Constraints

- Giữ [SCOPE.md](../../../SCOPE.md) và [AGENTS.md](../../../AGENTS.md). Không thay dependency, không đụng thay đổi của phiên khác. Mỗi mục là một thay đổi độc lập. Ký hiệu `crate/tệp` bên dưới tương ứng `crates/mehh-crate/src/tệp`, các đường dẫn bắt đầu bằng `crates/` hoặc `tools/` tính từ gốc.
- Chạy test mới trước và sau từng thay đổi, xác nhận đúng tên test đã chạy, đỏ đúng nguyên nhân rồi xanh. Grep toàn bộ caller khi đổi kiểu, policy hoặc wire format. Các biểu thức assert mô tả dữ liệu của fixture trong từng bước. Những lệnh có tên test mới chỉ dùng sau bước viết test. `running 0 tests` hoặc chỉ test cũ khớp bộ lọc đều chưa chứng minh đã tái hiện. Tên hàm mới là giao diện đề xuất.
- Mỗi crate sửa phải qua `cargo check -p <crate>`, `cargo clippy --no-deps -p <crate>` và `cargo test -p <crate> --lib`. Dùng thêm `cargo test -p mehh-cli --bin mehh` cho CLI. Mỗi lượt tối đa 2 crate, 180 giây, debug. Test thay đổi HOME, USERPROFILE, HOMEDRIVE, HOMEPATH hoặc biến provider phải dùng ENV_MUTEX/ENV_LOCK.
- Chốt mỗi mục bằng `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts`. Đồng bộ `eager_builtin_source`, `deferred_builtin_tools`, `tools` và `deferred_catalog` khi thay đổi tool. Giữ `Stop -> ToolUse` trừ `saw_stop_sequence`, SSE dùng `insert_custom_headers_protected`, kiểm tra `has_overflowed()` trước `replace`.
- Soát diff và chỉ commit file/hunk của mục khi triển khai. Không chạy benchmark trả phí trong các bước offline. Không đưa khóa, prompt, mã nguồn hay output thô vào số đo.

## Review Focus

- A0 · Chuỗi chỉ nằm trong comment hoặc test không được thỏa điều kiện kiểm tra MCP.
- A1 · Reload, đổi model hay benchmark không được tự kích hoạt workflow khác.
- A2 · Hai định nghĩa trùng tên và đường dẫn ngoài workspace không được tạo kết luận sai về caller.
- A3 · Nén giữa hai lượt tool không được làm mất cặp call/result hoặc nhân đôi dữ liệu phục hồi.
- A4–A5 · Test đã cũ và giao dịch bị người khác sửa đều phải hiện trạng thái không còn hợp lệ.

---

## A0 · Sửa đúng hai kiểm tra đang đỏ

**Tệp** · `crates/mehh-cli/tests/anti_drift_guardrails.rs`, `crates/mehh-cli/tests/common/mod.rs` (đọc), `crates/mehh-cli/tests/workspace_guardrails.rs` (đọc), `AGENTS.md`. Hai tệp cần sửa đang có thay đổi cục bộ. Khi thực thi, tích hợp trên bản đã thống nhất với người đang sửa, giữ nguyên mọi quy tắc.

**Giao diện** · Dùng `extract_production_views` và `extract_brace_span`. Lấy biên trong `code_only`, dùng đúng khoảng byte trên `comment_free` cho `extract_string_literals`. Chỉ cần sửa test nếu runtime đã có cả ba tên ở `coding-agent/agent_session/tools.rs`.

- [ ] Viết `mcp_helper_literals_ignore_comments_and_cfg_test` với tên thật, comment mồi, hàm `cfg(test)` mồi và dấu ngoặc trong string. `assert!(names.contains("list_mcp_resource_templates"))`, `assert!(!names.contains("decoy"))`. Xóa tên thật trong fixture phải làm kiểm tra từ chối.
- [ ] Chạy `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts --no-fail-fast`. Tái hiện tập tên rỗng và giới hạn 1.600 byte. Nếu cây đã đổi, xác minh lại trước khi đụng từng tệp.
- [ ] Sửa nơi chọn lát cắt. Rút gọn các từ lặp trong `AGENTS.md` nếu còn vượt trần. Không thêm literal mồi, thay ngưỡng, bỏ test hoặc sửa đường chạy production để khớp scanner.
- [ ] Chạy lại lệnh trên, yêu cầu 0 lỗi và fixture âm có tác dụng. Commit `test: read MCP literals from comment-free helper spans`, tách thay đổi hướng dẫn nếu cần.

## A1 · Chọn workflow ngay từ lúc khởi tạo

**Tệp** · Tạo `coding-agent/workflow.rs`. Sửa `coding-agent/lib.rs`, `coding-agent/agent_session/mod.rs`, `coding-agent/harness_policy.rs`, `cli/lib.rs`, `cli/bootstrap.rs`. Test thêm ở `coding-agent/agent_session/tests/reload.rs` và `crates/mehh-cli/tests/wiring_contracts.rs`. Thêm test khởi tạo vào `coding-agent/agent_session/tests/tools.rs`. Kiểm tra mọi chỗ dựng `SessionInitOptions` và `CliSessionOverrides`.

**Giao diện** · `CliArgs.workflow: Option<String>`, `CliSessionOverrides.workflow: Option<String>`. `WorkflowFeatures { map_query: bool, verify: bool, handoff: bool }`. `resolve_features(name: &str, profile: HarnessProfile, variant: Option<&str>, bundle: Option<&str>) -> Result<WorkflowFeatures, String>`. `AgentSession::workflow_features(&self) -> WorkflowFeatures` trả phần hiệu lực của phiên. Giữ riêng lựa chọn gốc và quyết định từng lượt. Tính map và handoff theo `SessionHarnessPolicy`, tính verify theo `TurnHarnessPolicy.completion_gate` của model thực sự chạy.

- [ ] Viết `workflow_default_code_minimal_and_bench_matrix`. Với Guided, default → `(false,false,false)`, code → `(true,true,true)`. Minimal không nâng profile. `bundle=map,handoff` và default → `(true,false,true)` trên Guided. `assert!(resolve_features("typo", guided, None, None).is_err())`. Kiểm tra Auto × Frontier → Minimal, Auto × Standard → Guided, chuyển lead/worker khác tier và chọn công cụ thủ công qua `--tools`.
- [ ] Chạy `cargo test -p mehh-coding-agent --lib workflow_`, kiểm tra thất bại do chưa có phân giải. Test CLI cả print/TUI, reload sau khi đổi setting project.
- [ ] Thêm `--workflow default|code` cho bản thường. Cấu hình này chỉ đến từ CLI. Từ chối workflow khác default trong bản có `MEHH_BENCH_VARIANT`. Với bản thường, C7 sẽ dùng lại `--bench-summary` cho thí nghiệm riêng và ngăn trộn kết quả với Baseline A. Bản benchmark giữ nguyên cờ biên dịch và policy từng cơ chế, kể cả ngoại lệ Minimal hiện hành. Ở bản thường lấy giao với profile, quyền cha và trần L1. Giữ profile phiên theo vòng đời hiện có, tính lại giới hạn từng lượt khi đổi model. Không tự chuyển Auto thành Guided. Các đường tạo phiên mới, TUI, print, resume và reload cùng lấy cấu hình này.
- [ ] Truyền lựa chọn vào `SessionInitOptions` trước `new_with_options`. [bootstrap.rs](../../../crates/mehh-cli/src/bootstrap.rs#L433) đang gắn CLI overrides sau khi tạo session, trong khi [tool mặc định](../../../crates/mehh-coding-agent/src/agent_session/mod.rs#L1305) có thể đã được tạo. Kiểm tra cả đường mặc định và khởi tạo trễ. Khi đổi profile tường minh, xây lại tool chịu ảnh hưởng trước khi dựng prompt. Tránh hai bản schema khác nhau trong cùng phiên.
- [ ] Chạy lại test và `cargo test -p mehh-cli --bin mehh bootstrap`. Đảm bảo chế độ cũ có request đầu tiên giống fixture cũ. Commit `feat: resolve opt-in workflow at session startup`. Chỉ công bố cho người dùng khi A2–A4 đã nối đủ.

## A2 · Tìm định nghĩa, điểm sử dụng và test liên quan

**Tệp** · `tools/analyze.rs`, `tools/lib.rs`, `coding-agent/system_prompt.rs`, `coding-agent/agent_session/mod.rs`, `coding-agent/agent_session/tools.rs`, `coding-agent/agent_session/tests/tools.rs`, `crates/mehh-cli/tests/anti_drift_guardrails.rs`.

**Giao diện** · Thêm `ToolRuntimeOptions.repo_map_query: bool`, `AnalyzeTool::with_repo_map_query(self, enabled: bool) -> Self`. Giữ `analyze_repo_map(cwd: &Path, dir_path: &Path, query: Option<&str>, cancel: &CancellationToken) -> Result<String, String>` và giới hạn 6.000 byte. Hàm khởi tạo tool không có session giữ mặc định biên dịch cũ.

- [ ] Viết `workflow_map_schema_prompt_and_execution_agree`. Tạo repo tạm có định nghĩa `DecodeRow`, caller trong crate khác, test hồi quy và 30 file nhiễu. `assert!(top_five.contains(&"core/src/row.rs"))`, `assert!(map.len() <= 6000)`. Xác nhận vị trí caller và test bằng grep và đọc file riêng. Không yêu cầu bản đồ ký hiệu tự dựng được đồ thị gọi hàm. Thêm trường hợp thiếu quyền, đường dẫn qua symlink và hai kiểu cùng tên.
- [ ] Chạy `cargo test -p mehh-coding-agent --lib workflow_map` và `cargo test -p mehh-tools --lib repo_map`. Bản thường hiện không có query trong schema khi chọn code.
- [ ] Cấp cùng quyết định A1 cho schema, mô tả, ví dụ, thực thi, prompt Guided và bộ tool cha/con sau reload. Cập nhật các constructor `ToolRuntimeOptions` và guardrail tương ứng. Tận dụng bộ xếp hạng đang có, chỉ chỉnh nếu fixture sai. Kiểm tra `agent_session/tools.rs` khi rebuild catalog và refresh subagent. Không quảng bá tham số trong system prompt khi tool không khả dụng. Không đổi thứ tự công cụ của bản mặc định.
- [ ] Với yêu cầu nhiều file, hướng dẫn tìm định nghĩa → `grep` theo tên để rà caller và test → `focus` hoặc `read` kiểm tra từng vị trí → ghi phạm vi và điều kiện đạt vào checklist. Ca debug bắt đầu bằng ca lỗi nhỏ nhất, ghi giả thuyết bị loại. Không ép các bước này lên sửa nhỏ. Kiểm tra prompt không gợi ý tool đã bị lọc.
- [ ] Chạy lại cả hai lệnh. Ghi top-5 và số byte cho fixture. Commit `feat: expose bounded repo queries consistently in code workflow`.

## A3 · Giữ ngữ cảnh qua nén và bàn giao

**Tệp** · `coding-agent/agent_session/mod.rs`, `coding-agent/agent_session/compaction.rs`, `coding-agent/agent_session/prompt.rs`, `coding-agent/verification_state.rs`, `interactive/commands/mod.rs`. Test ở `coding-agent/agent_session/tests/compaction.rs`, `agent/agent_loop/tests.rs` và `interactive/tests/commands.rs`.

**Giao diện** · Giữ `AgentSession::compaction_handoff_options(&self) -> Option<String>`. Nối cờ handoff từ A1 vào tất cả đường gọi, dùng `VerificationState::handoff_sections`, `RecentFilesTracker` và các context edit sẵn có.

- [ ] Viết `workflow_handoff_once_after_overflow` với hai lượt đọc trả ngược thứ tự, một edit, một test lỗi, một tool có spill và compact. Kiểm tra request thực nhận ở `FauxProvider` trên repo trusted. `assert_eq!(restored.matches("<recent_files>").count(), 1)` khi có tệp hợp lệ. `assert_eq!(result_ids, call_ids)`, `assert_eq!(write_started_before_reads_finished, false)`. Thêm đường hủy giữa chừng, tệp bị xóa, credential bị chặn và fork khác workspace.
- [ ] Chạy `cargo test -p mehh-coding-agent --lib workflow_handoff`. Bản cũ thiếu phần bằng chứng ở bản thường. Chạy `cargo test -p mehh-agent --lib speculative` để khóa hành vi đã có.
- [ ] Tách ca nén và ca chuyển phiên. Sau nén, [hook chuẩn bị prompt](../../../crates/mehh-coding-agent/src/agent_session/prompt.rs#L1068) chỉ gắn manifest ở phần ngữ cảnh gửi provider. `strip_recent_files_from_messages` phải loại phần sinh ra trước khi lưu. Kiểm tra 1 bản trong request phù hợp, 0 bản trong JSONL, 0 bản ở phiên không trusted. Không yêu cầu manifest này xuất hiện trong phiên con.
- [ ] Với `/handoff`, lấy mục tiêu, việc còn mở và bằng chứng trước khi chuyển phiên qua [handoff_seed](../../../crates/mehh-interactive/src/commands/mod.rs#L858). Ghi nhãn lịch sử, không khôi phục trạng thái pass hoặc quyền cũ. Đường dẫn chỉ xuất hiện khi còn hợp lệ và được phép. Sau hai request liên tiếp không có edit ngữ cảnh, so byte tiền tố tĩnh và preview ổn định. Nếu đã ổn, chỉ thêm hồi quy. Khi có context edit chủ đích, cho phép khác từ vị trí sửa.
- [ ] Chạy lại các lệnh và `cargo test -p mehh-interactive --lib handoff`. Cả compact chủ động và phục hồi overflow đều phải qua. Commit `feat: preserve scoped verification context across compaction`.

## A4 · Trả lời rõ phần nào đã kiểm tra

**Tệp** · `coding-agent/verification_state.rs`, `coding-agent/agent_session/prompt.rs`, `coding-agent/subagent/runner.rs`, `coding-agent/post_edit_check.rs`, `interactive/commands/mod.rs`, `interactive/tests/commands.rs`, `crates/mehh-cli/tests/anti_drift_guardrails.rs` và `README.md`. Thêm `coding-agent/agent_session/mod.rs` cho hàm đọc trạng thái và `coding-agent/agent_session/tools.rs` để truyền lựa chọn cho coding child.

**Giao diện** · `VerificationState::check_status(&self) -> CheckStatus` với `NoEvidence | NeedsRetest | Failed | Passed`. L1 hiển thị tách riêng. `AgentSession::check_status(&self) -> CheckStatus` là ảnh chụp chỉ đọc cho UI. Không nhận lệnh mới từ nội dung model.

- [ ] Viết `workflow_verify_fail_edit_pass_edit`. Chuỗi fail → edit → pass → edit lần lượt trả `Failed`, `NeedsRetest`, `Passed`, `NeedsRetest`. `assert_ne!(l1_only.check_status(), CheckStatus::Passed)`. Khi chưa có test thì dùng `NoEvidence` nếu chưa sửa code, `NeedsRetest` nếu vừa sửa. Thử timeout, từ chối, lỗi git snapshot, sửa từ shell, không có quyền, file chỉ là tài liệu và người dùng gửi steering trước lúc nhắc. Ca bắt buộc khác gồm `Passed → edit → Failed`, `Failed → edit → Failed` và sửa qua `call_deferred_tool`. Dùng dấu hiệu đã chạy lệnh thực sự để phân biệt bị chặn với test báo lỗi.
- [ ] Chạy `cargo test -p mehh-coding-agent --lib workflow_verify`. Xác nhận chưa có trạng thái mới và ở bản thường chưa phát lời nhắc Guided.
- [ ] Giữ [quan sát sau tool](../../../crates/mehh-coding-agent/src/agent_session/prompt.rs#L905) đang có. Cờ verify kiểm soát snapshot và nhắc, không tắt việc ghi nhận kết quả trực tiếp. `mark_unverified_code_edit` xóa `test_outcome`. Ưu tiên `Failed` của lần chạy mới nhất trước cờ sửa chưa xác minh, sau đó mới xét `NeedsRetest`, `Passed` và `NoEvidence`. Không tự suy luận “tất cả test đã qua” từ một lệnh.
- [ ] Phân biệt phát hiện thay đổi và xác nhận ai đã sửa. [apply_git_snapshot_delta](../../../crates/mehh-coding-agent/src/verification_state.rs#L515) so sánh đường dẫn, kích thước và thời gian sửa. Chỉ dùng để đánh dấu nghi ngờ. Mất snapshot hoặc hủy không được cấp thêm bằng chứng. Lệnh trực tiếp thành công chỉ xác nhận lệnh đó. Khi không xác định được nguồn thay đổi, không gửi diff cho reviewer.
- [ ] Nối cùng quyết định A1 ở snapshot đầu prompt, hook kết thúc, khởi tạo và kết thúc coding child. Giữ `SoftNudge` tối đa một lần được tiêu thụ, ưu tiên điều hướng của người dùng. Không tự cấp quyền chạy lệnh L1.
- [ ] Hiện ở `/session` và phần handoff. Giữ schema print hiện có. Kiểm tra `cargo test -p mehh-coding-agent --lib dc_gate`, test mới và `cargo test -p mehh-interactive --lib workflow_verify` với test mới `workflow_verify_session_reports_stale_status`. Thêm ví dụ refactor/debug vào README. Commit `feat: report current verification evidence and stale edits`.

## A5 · Xem trước giao dịch hoàn tác

**Tệp** · `tools/undo_edit.rs`, `tools/undo_edit/prepare.rs`, `tools/undo_edit/tests.rs`, `interactive/commands/mod.rs`, `interactive/tests/commands.rs`. Nối qua `coding-agent/agent_session/mod.rs` và kiểm thử `coding-agent/agent_session/tests/lifecycle.rs`.

**Giao diện** · `EditUndoStore::preview_last_transaction(&self, policy: &PathPolicy, cancel: &CancellationToken) -> Result<Option<UndoPreview>, String>` là hàm async. `UndoPreview { id: u64, paths: Vec<PathBuf>, has_drift: bool }`. Chỉ cung cấp đường dẫn đã được phép đọc, không nhúng nội dung snapshot.

- [ ] Viết `undo_preview_checks_drift_without_mutation` cho giao dịch rename và edit. `assert!(preview.has_drift)` khi tệp đã bị sửa bên ngoài. `assert_eq!(before_disk, after_disk)` và ID trên đỉnh stack giữ nguyên. Kiểm tra stack rỗng, hủy, symlink đổi đích và thay đổi sau preview.
- [ ] Chạy `cargo test -p mehh-tools --lib undo_preview`, xác nhận thiếu API. Dùng cùng bước kiểm tra target và drift ở `prepare_transaction_undo`, không lấy phần tử khỏi stack, không ghi file tạm vào workspace. Phân biệt lỗi đọc hoặc phạm vi bị cấm với drift. Tái sử dụng khóa theo các đường dẫn trong [undo thật](../../../crates/mehh-tools/src/undo_edit.rs#L602), kiểm tra lại ID sau khi lấy khóa. Dùng kết quả kiểm tra drift có kiểu, không dò chuỗi lỗi. Không đọc bằng `force=true`.
- [ ] Thêm `/undo --preview` và help. Từ chối tổ hợp với `--force`. Trước khi undo thật, kiểm tra lại giao dịch và quyền trên đĩa. Không dùng preview làm giấy phép ghi. Báo rõ giới hạn giao dịch cuối và việc không phục hồi tác động shell. Giữ các chốt busy, trust, chat, sandbox và `--no-approve` như [lệnh hiện hành](../../../crates/mehh-interactive/src/commands/mod.rs#L1194). Giao đường dẫn với cả policy đọc và policy ghi hiệu lực. Sau `finish_session_switch` stack bị xóa, preview phải báo rỗng khi resume, fork hoặc handoff.
- [ ] Chạy lại test và `cargo test -p mehh-interactive --lib undo`. Commit `feat: preview the last edit transaction safely`.

**Nghiệm thu tích hợp** · Trong repo tạm có thay đổi sẵn của người dùng, tái hiện test lỗi ở crate B, sửa kiểu ở A và caller ở B, nén, chạy lại test B, xem trạng thái, sửa một file bằng tay và preview. Kiểm tra bản sửa tay còn nguyên, không có đường dẫn ra ngoài, default giữ hành vi cũ. Dùng đúng ca này làm đối chứng cho C6. Làm bước preview trong chính phiên đã sửa trước khi bàn giao. Kiểm tra độc lập phiên con không thể undo giao dịch của cha.
