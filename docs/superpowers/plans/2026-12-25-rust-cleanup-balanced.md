# Dọn 11 file Rust theo phương án B — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bỏ luồng không chạy và logic trùng, giới hạn bộ nhớ undo, giữ tương thích và bảo mật.

**Architecture:** Giữ module gốc làm điểm vào. Chia thành sáu nhánh có thể kiểm thử riêng: session, undo, search, TUI, MCP, quyền. Chỉ chuyển file sau khi khóa hành vi.

**Tech Stack:** Rust, Cargo, Tokio, fake engine, fake provider và test transport có sẵn.

**Spec:** [Thiết kế B sau review](../specs/2026-12-25-rust-cleanup-balanced-design.md).
**Trạng thái:** Đã hoàn tất và merge tại commit `2f168d1` (`merge: integrate 2026-12-25-rust-cleanup-balanced`); giữ làm tài liệu tham chiếu lịch sử (lưu ý `mehh-coding-agent/src/interactive/` sau đó đã tách sang `crates/mehh-interactive/`).

## Global Constraints

- Đọc `AGENTS.md` trước. Không đụng file bẩn của phiên khác, manifest, dependency, API public, key TOML/YAML, schema, wire format, thứ tự quyền, chính sách mạng. Không port RustXNG.
- Không xóa test để xanh, thêm `allow(dead_code)`, wrapper một caller hay ngoại lệ guardrail. 31 API chưa thấy caller không phải danh sách xóa.
- Giữ `Stop->ToolUse` trừ `saw_stop_sequence`, `insert_custom_headers_protected`, `has_overflowed()` trước `replace`. Cô lập HOME, USERPROFILE, HOMEDRIVE, HOMEPATH và biến provider dưới `ENV_MUTEX`/`ENV_LOCK`, khôi phục sau test.
- fastsh với `cwd` trong tham số. Từng lệnh Cargo riêng, `timeout_ms: 180000`, 1–2 crate. Không chạy cả workspace, `--release`, dùng chung `CARGO_TARGET_DIR` hay gọi mạng thật.
- Undo: history 16 MiB, từng pre-image 4 MiB, mỗi đầu vào diff 4 MiB. Ngân sách mới độc lập: 16 MiB payload mỗi transaction, scratch 64 KiB. FIFO tối đa 1.024 key rỗng.
- Windows kiểm case-only/readonly; Unix kiểm permissions/symlink. Timeout, 0 test, ignored, thiếu OS hoặc bị loại bởi cfg không tính pass.

## Review Focus

1. **1c:** hết ngân sách giữa hai đầu move không được ghi dù force. Phân biệt file thực sự oversized.
2. **1e:** absent → push → pop → absent trong lúc duyệt phải chặn token cũ, không đổi revision của file khác còn history.
3. **2a:** local-only kèm bang, raw content hoặc research không gọi mạng, sitemap hay LLM.
4. **4a:** hai approval liền nhau xen Paste/Key/Mouse không được dùng input cũ duyệt yêu cầu mới.
5. **3e:** timeout trong send, initialize, hoặc tiến độ liên tục không phát cancel sai hay hai lần.

---

## Bản đồ file và cổng kiểm tra

Từ root: `A = crates/mehh-coding-agent/src`, `U = crates/mehh-tools/src`, `S = crates/mehh-search/src`, `T = crates/mehh-tui/src`, `M = crates/mehh-mcp/src`, `G = crates/mehh-cli/tests`. Mở rộng `{a,b}` thành hai đường dẫn. Test mới nằm trong module test ở file ghi trong task, trừ khi chỉ rõ khác.

| Nhánh | File gốc | Đích theo trách nhiệm |
|---|---|---|
| Session ngoài 11 file | `A/agent_session/{mod,tools,tests}.rs`, `A/subagent/runner.rs` | Không tách |
| Undo | `U/undo_edit.rs`, `U/core/fs.rs`, `U/apply_patch/tool.rs`, test ở `A/tool_inspection.rs` | `U/undo_edit/{store,prepare,rollback,diff}.rs` |
| Search | `S/aggregator.rs`, `S/settings.rs`, `S/results/mod.rs`, `S/fetch/direct.rs` | `S/aggregator/{selection,execution}.rs`, `S/settings/extra.rs`, `S/fetch/direct/cache.rs`; caller `S/engine/mod.rs` |
| TUI | `T/components/editor.rs`, `A/interactive/events/mod.rs`, `A/interactive/render.rs` | `T/ansi.rs`, `T/components/editor/navigation.rs`, `A/interactive/events/input.rs`, `A/interactive/render/{markdown,transcript,dock}.rs` |
| MCP | `M/client.rs`, `M/tool_adapter.rs` | `M/client/{reader,request}.rs`; close/Drop ở parent |
| Quyền | `A/permissions.rs` | `A/permissions/{normalize,store,evaluate}.rs` |
| Guardrail | `G/{anti_drift_guardrails,workspace_guardrails,wiring_contracts}.rs` | Chỉnh scanner bị ảnh hưởng cùng commit |

`L(crate, filter)` = `cargo test -p crate --lib filter`. Nhiều filter phân cách bằng dấu phẩy nghĩa là chạy từng lệnh riêng. Ví dụ `L(mehh-tools, undo_budget_)` → `cargo test -p mehh-tools --lib undo_budget_`. So tên chạy với `cargo test -p crate --lib -- --list` và `cargo test -p crate --lib -- --ignored --list`. Mỗi cổng dưới đây cần exit 0 và chạy đúng test.

| Cổng | Lệnh |
|---|---|
| U | `cargo test -p mehh-tools --test test_undo_edit --test test_regressions` |
| S | `cargo test -p mehh-search --test redirect_policy` rồi `cargo check -p mehh-tools` |
| A | `cargo test -p mehh-coding-agent --test test_approval_gate --test test_interactive_approvals --test test_tool_inspection` |
| M | `cargo test -p mehh-mcp --test test_annotations` |
| G | `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts` |

**C — commit:** trước mỗi task và trước stage kiểm `git status --short`. Chỉ `git add -- <file của task>`. Đọc `git diff --cached`, `git diff --cached --check`, `git diff --cached --name-only`. Dừng nếu index lẫn việc khác. Dùng `git commit -m "<tên sau C>" -- <cùng danh sách>`. Không commit rỗng. Tách fix, tối ưu, xóa, di chuyển. Lỗi compile/fixture không phải test đỏ hợp lệ. Refactor cần test đặc trưng xanh trước và sau. Task blocked chỉ chặn nhánh phụ thuộc, không cho phép kết luận đã xong.

**D — di chuyển:** áp dụng ngay khi đổi vị trí handler hoặc module. Tra `rg -n 'include_str!|read_to_string|\.rs"' crates/mehh-cli/tests` và tên hàm toàn repo. Giữ cfg, visibility, re-export. Cập nhật scanner đọc code thật trong cùng commit; fixture thiếu handler hoặc thêm HTTP builder phải bị phát hiện. Không tăng budget. Chạy G và cổng subsystem trước C. Scanner đang bẩn hoặc thiếu quyền sửa thì dừng di chuyển.

## Wave 0 — Baseline

### Task 0a: Xác định bản sạch và quyền sở hữu

**Files:** bảng trên, `S/{localindex,query,research/executor}.rs`, `U/web/backend.rs`, `crates/mehh-execpolicy/src/lib.rs` chỉ đọc. **Interfaces:** SHA `BASE`, danh sách test, file → chủ phiên → trạng thái.

- [ ] Ghi `git rev-parse HEAD`, `git status --short`, `git diff --cached --name-only`, `rustc -Vv`, `cargo -V`. `0c5a9ba` là mốc thiết kế. 2.036 pass/1 fail/2 ignored là audit bản bẩn, không cộng vào baseline.
- [ ] Khi được giao triển khai, dùng `superpowers:using-git-worktrees` cho checkout riêng đúng BASE. Xác nhận `git status --porcelain` rỗng. Không sao chép patch/test chưa commit. Đối chứng bản bẩn cần chủ phiên cho phép và target riêng.
- [ ] Kiểm target bằng `cargo metadata --no-deps --format-version 1`. Chạy ma trận 7a trên bản sạch, lưu exit code, fail/ignored, OS và log dưới `%TEMP%`. Phân loại lỗi nền trước khi làm task liên quan.
- [ ] Với từng symbol định bỏ, chạy `git grep -n -w <symbol> <SHA> -- crates docs`; kiểm re-export, cfg, macro, trait, tên dạng chuỗi và test. Ghi giữ/xóa/blocked, số dòng và test từng module. Chỉ xóa phần thuộc quyền được giao và bị chính thay đổi làm lỗi thời.

### Task 0b: Fixture hiệu năng sau 0a

**Files:** test ở `S/results/mod.rs`, `U/undo_edit.rs`, `T/components/editor.rs`, `A/interactive/tests.rs`. **Interfaces:** `#[ignore]` test `cleanup_measure_*` xuất case, samples, median, p95 và counter.

- [ ] Dùng `Instant`, `std::hint::black_box`, fake session. Không đo setup. Search: 100 snippet ≥80 ký tự chuẩn hóa, chia 100 bucket hoặc một bucket. Editor: 10.000 ký tự NFD/CJK/ZWJ, width 80. Frame: 1.000/10.000 item, 100×30, cache lạnh/nóng riêng.
- [ ] Undo: 256 file × 4 KiB; 8 MiB + 8 MiB; 8 MiB + (8 MiB + 1 byte). Transaction mới mỗi lượt. Đo prepare riêng. Ghi đỉnh len, capacity, số revision sau 2.049 key, RSS nếu có. Không so thời gian từ chối với thành công.
- [ ] Chạy `cargo test -p crate --lib cleanup_measure_ -- --ignored --nocapture --test-threads=1` riêng cho `mehh-search`, `mehh-tools`, `mehh-tui`, `mehh-coding-agent`. Mỗi case 3 lần làm nóng, 20 mẫu. Sắp tăng, median trung bình mẫu 10–11, p95 mẫu 19. Lưu dữ liệu gốc.
- [ ] C: `test: establish deterministic cleanup measurements`. Ghi SHA fixture làm mốc hiệu năng riêng.

## Wave 1 — Sửa hành vi có bằng chứng

### Task 1a: Identity khi đổi model/handler (sau 0a, cần quyền session)

**Files:** `A/agent_session/{mod,tools,tests}.rs`, đọc `A/subagent/runner.rs`. **Interfaces:** giữ `AgentSession::set_model(&mut self, model: Model, provider: Arc<dyn LlmProvider>)` và setter handler.

- [ ] Chạy `cargo test -p mehh-coding-agent --lib set_approval_handler_and_set_model_take_effect_in_existing_subagent_without_rebuilding`. Chỉ sửa nếu đỏ đúng `Arc::ptr_eq(&before_sub, after_sub)` trên bản sạch. Nếu chỉ lỗi ở bản bẩn, trả chủ phiên, ghi không tái hiện.
- [ ] Kiểm identity sau từng setter. Giữ `assert_eq!(handler.calls.load(Ordering::SeqCst), 1)` và `assert_eq!(next_provider.recorded_requests().len(), 2)` khi chạy chính Arc cũ. Kiểm model, worker khác provider, key đã xóa và cache.
- [ ] Lần theo constructor và nơi runner đọc từng giá trị. Chỉ bỏ refresh cho thay đổi đã đi qua live slot, sau khi cập nhật slot và cache. Nếu worker vẫn chụp trạng thái cũ, dừng xin duyệt thay đổi wiring.
- [ ] Chạy lại test trên và `L(mehh-coding-agent, set_model_updates_lead_worker_state, cross_provider_worker_uses_worker_key_at_turn_zero, clear_provider_api_keys_evicts_cache_only_subagent_credential, subagent_child_tools_survive_approval_and_api_key_refresh)`, A.
- [ ] C: `fix(session): preserve live subagent identity across model changes`.

### Task 1b: Đồng bộ rebuild độc lập (sau 0a, tuần tự với 1a nếu cùng file)

**Files:** `A/agent_session/{tests,tools}.rs`. **Interfaces:** `rebuild_tool_exposure_inner(&mut self, refresh_subagent: bool)`; giữ số lần dựng khi bootstrap deferred.

- [ ] Trên checkout sạch thêm `cleanup_rebuild_subagent_slots_agree` từ fixture bootstrap đã commit. Kiểm Full, Core4WithDeferred, ExactAllowlist không có subagent, refresh true/false. Với mỗi slot thật hiện diện, `assert!(Arc::ptr_eq(expected, actual))`. Kiểm dispatch catalog đúng bản sau refresh. Không so Arc proxy với tool thật. Không thêm lại tool bị lọc.
- [ ] Chạy `L(mehh-coding-agent, cleanup_rebuild_subagent_slots_agree, bootstrap_with_mcp_or_codemode_does_not_build_subagent_before_finish_when_deferred)`. Không dùng test của checkout bẩn. Nếu xanh chỉ giữ test bổ sung có giá trị.
- [ ] Nếu đỏ do danh sách cũ ghi đè, đồng bộ `eager_builtin_source`, `deferred_builtin_tools`, `tools`, `deferred_catalog` sau gán. Không dựng thừa trước finish. Chạy lại hai filter, 1a và A.
- [ ] C: `fix(session): synchronize refreshed subagent slots` hoặc `test(session): pin rebuild identity` nếu chỉ thêm test.

### Task 1c: Ngân sách snapshot theo transaction (sau 0b)

**Files:** `U/undo_edit.rs`, `crates/mehh-tools/tests/test_undo_edit.rs`. **Interfaces:** `SnapshotBudget { retained: usize, scratch: Vec<u8> }`, `async fn read(&mut self, path: &Path, cancel: &CancellationToken) -> Result<DiskSnapshot, String>`; giữ chữ ký public. Không thay `read_file_bounded` ở `U/core/fs.rs`.

- [ ] Thêm `undo_budget_exact_and_plus_one`, `undo_budget_move_counts_both_ends`, `undo_budget_oversized_is_not_aggregate`. Dùng pre-image nhỏ, hash đúng cho dữ liệu hiện tại. Hai file 8 MiB + 8 MiB thành công; cộng 1 byte vào file thứ hai phải lỗi cả hai giá trị force. Move có source tồn tại dùng force để chạm cả hai lần đọc. Case-only tính đúng số lần đọc thực.
- [ ] Kiểm `assert_eq!(disk_after, disk_before)`, `assert_eq!(tx_after, tx_before)`, `assert_eq!(revision_after, revision_before)` và không tạo parent khi vượt tổng. Thử ngân sách còn 0 với file rỗng, file 1 byte và file 16 MiB + 1. Giữ nhánh drift/force/oversized của từng caller. Thêm lỗi I/O, hủy giữa khối và trước phase 2.
- [ ] Chạy `L(mehh-tools, undo_budget_)`. Trước sửa phải thấy ít nhất case vượt tổng chưa bị chặn, không phải lỗi policy, drift hay history quá lớn.
- [ ] Trong `prepare_transaction_undo`, tạo đúng một budget. Truyền `&mut SnapshotBudget` và `&CancellationToken` vào `read_bounded_disk_snapshot` và `read_checked_bytes_for_drift`, gồm cả hai endpoint move. Bảo toàn kiểm tra metadata, path/queue/inspected target, hash và lỗi từng nhánh. Không thay đường đọc diff per-file.
- [ ] Dùng `MAX_TX_DISK_BYTES: usize = 16 * 1024 * 1024` độc lập lịch sử. Đọc tối đa `min(65536, giới_hạn_file + 1 - đã_đọc)` mỗi lượt. Kiểm hủy, lỗi I/O và cộng có kiểm tra tràn. Trước append kiểm phần còn lại. Khi vượt, thả Vec đang tích lũy; đếm tiếp bằng scratch đến EOF hoặc byte thăm dò. Nếu vượt ngưỡng file, trả `PresentOversized`; nếu EOF trong ngưỡng nhưng vượt tổng, trả lỗi chứa `undo snapshot budget exceeded`. Chỉ cộng retained khi trả `Present`.
- [ ] Kiểm `assert!(retained + accumulating <= 16 * 1024 * 1024)` và `assert_eq!(scratch.len(), 65536)` mỗi khối qua instrumentation test. Trần logic 16.842.752 byte trong prepare, không phải RSS. Chạy lại `L(mehh-tools, undo_budget_, undo_last_transaction_)`, U và đo 0b.
- [ ] C: `fix(undo): bound transaction disk snapshots before mutation`.

### Task 1d: Chia sẻ buffer rollback (sau 1c)

**Files:** `U/{undo_edit,core/fs,apply_patch/tool}.rs`. **Interfaces:** `DiskSnapshot::Present(Arc<Vec<u8>>)`; `RollbackStep::{RestoreFile,CaseRenameBack}.bytes: Arc<Vec<u8>>`. Không đổi `pre_bytes: Arc<[u8]>` hay `FileSnapshot` public.

- [ ] `rg -n 'RollbackStep|DiskSnapshot::Present' crates` để kiểm mọi constructor, pattern và test. Thêm `undo_snapshot_buffer_identity` so `as_ptr()` của payload không rỗng trước/sau lập log ghi, xóa, case rename. `L(mehh-tools, undo_snapshot_buffer_identity)` phải thấy copy cũ.
- [ ] Chuyển Vec sở hữu bằng `Arc::new`, dùng `Arc::clone` khi chia sẻ. Áp dụng cả apply_patch và test `core/fs.rs`. Dùng slice trong `run_rollback` và `build_transaction_undo_diff`, không copy ngược. Giữ ngưỡng diff 4 MiB.
- [ ] Chạy `L(mehh-tools, undo_snapshot_buffer_identity, undo_last_transaction_, apply_patch, rollback)`, U, đo lại 0b. Kiểm lỗi giữa phase 2 trả cả lỗi gốc lẫn lỗi rollback.
- [ ] C: `perf(undo): share disk buffers with rollback and diff`.

### Task 1e: Giới hạn revision không tái sử dụng approval (sau 0b, tuần tự với 1c–d)

**Files:** `U/undo_edit.rs`; test riêng tại `A/tool_inspection.rs` sau khi có quyền. **Interfaces:** giữ `bump_file_revision(&mut self, key: &str)` và `current_file_revision(&self, key: &str) -> u64`. Thêm `empty_revision_keys: VecDeque<String>` trong `EditUndoStoreInner`, tách biệt `order`.

- [ ] Mở rộng `file_revision_advances_across_push_pop_and_clear` bằng `undo_revision_fifo_bound`, `undo_revision_unrelated_keys`, `undo_revision_move_eviction`. Giữ A có history, B rỗng có revision, C chưa có. Pop D không đổi A/B/C trước khi FIFO tràn. Push lại B loại khỏi FIFO. Sau 1.025 và 2.049 key khác nhau kiểm `assert!(inner.file_revisions.len() <= inner.snapshots.len() + 1024)`; không trùng key và không mất revision của A.
- [ ] Trong `undo_revision_approval_aba`, dùng handler giả thay history giữa fresh và post: absent → push → pop, có/không thu hồi bản ghi. Kiểm `assert!(result.block)` và lý do target/transaction changed. Đối chứng giữ nguyên A có history khi thu hồi B: không block do revision. C không có bản ghi được phép phải duyệt lại khi floor đổi. Test cả clear, invalidate, move hai đầu, transaction removal và eviction theo bytes/entries.
- [ ] Chạy `L(mehh-tools, undo_revision_, file_revision_advances_, detaching_move_)` và `L(mehh-coding-agent, undo_revision_approval_aba)`. Trước sửa map vượt ngưỡng; test chặn stale phải giữ xanh.
- [ ] Dưới mutex, cấp revision mới sau mutation. Loại vị trí cũ của key, đưa vào cuối FIFO chỉ khi không còn history. Khi vượt `MAX_TOTAL_UNDO_ENTRIES`, loại key rỗng lâu nhất, xóa entry và cấp revision mới khác cho floor. `clear` xóa cả hai cấu trúc và nâng floor. Kiểm mọi nơi bump và detach; không thay phép so sánh hậu approval hay validation target dưới queue.
- [ ] Chạy lại các filter, U, A và đo 0b. Nếu test integration bị chặn do quyền sở hữu thì chưa nghiệm thu task.
- [ ] C: `fix(undo): bound empty revisions and invalidate stale approvals`.

### Task 1f: Hai lỗi TUI nghi vấn (sau 0b, độc lập nhau)

**Files:** `T/components/editor.rs`, `A/interactive/events/mod.rs`, `A/interactive/tests.rs`. **Interfaces:** giữ `render_with_options(&self, width: usize, theme: &Theme, max_lines: usize) -> Vec<String>` và luồng Paste hiện tại.

- [ ] `cleanup_history_cursor_visible`: Ctrl-R, query NFD dài, có/không match, width 8 và max_lines 1/2. `assert_eq!(rows.concat().matches(CURSOR_MARKER).count(), 1)`; width 0 trả rỗng. Chạy `L(mehh-tui, cleanup_history_cursor_visible)`. Nếu đỏ vì truncate đầu, chọn cửa sổ chứa marker, giữ sanitize. Chạy lại cùng `ctrl_r_history_search_`, `visible_window_keeps_cursor_`. C riêng: `fix(editor): keep history cursor visible`.
- [ ] `cleanup_paste_warm_redraw`: autocomplete vừa warm, paste không sửa text, không tín hiệu khác; kiểm frame thay đổi có render, selector/approval không gọi autocomplete. Chạy `L(mehh-coding-agent, cleanup_paste_warm_redraw)`. Chỉ nếu đỏ và tái hiện được trên đường thật mới thêm cờ warmed vào quyết định redraw. Chạy lại và A. C riêng: `fix(tui): redraw warmed completions on paste`.
- [ ] Trường hợp không tái hiện, ghi fixture và giữ nguyên hành vi. Không trộn giả thuyết vào refactor wave 4.

## Wave 2 — Chỉ bỏ code có bằng chứng

### Task 2a: Khóa chế độ tìm kiếm trước khi bỏ scheduler (sau 0a)

**Files:** `S/aggregator.rs`, `S/research/executor.rs` (test); đọc `S/{localindex,query,results/mod}.rs`, `U/web/backend.rs`. **Interfaces:** `Searcher::search(&self, request: SearchRequest) -> SearchResponse` và `reload_local_indexes(&self)` không đổi.

- [ ] Dùng `orchestration_tests::{FakeEngine,searcher,query}` cho `cleanup_index_modes`. Ghi thứ tự URL, lỗi, số lần gọi, `search_mode` và `fallback_used` của Hybrid ngầm/explicit, explain, LocalFirst, ExternalOnly, LocalOnly, strict, bang nguồn local/wiki và offline. Kiểm LocalFirst có external thật mới báo fallback. Không đổi `None` thành `Some(false)`.
- [ ] Với LocalOnly explicit, registry có fake engine, truy vấn thường không index: `assert_eq!(response.error.as_deref(), Some("no engine selected for this request"))`, `assert!(fake.queries.lock().unwrap().is_empty())`. Strict external có lỗi unknown riêng. Sau reload `assert!(!searcher.has_open_index())`. Thử raw content và `cleanup_index_research_local_only` với default LocalOnly, provider giả đếm trang/sitemap/LLM: cả ba bằng 0.
- [ ] Chạy `L(mehh-search, cleanup_index_, pinned_offline_failure_or_empty_answer_stays_scoped, official_lookups_are_started_once_and_respect_source_selection)`, S. C: `test(search): pin embedded mode and no-network contracts`.

### Task 2b: Bỏ xử lý index bất khả thi (sau 2a)

**Files:** `S/aggregator.rs`. **Interfaces:** giữ `Searcher`, `IndexHandle`, `local_index`, `wiki_index`, `is_local_only`, `has_open_index`, reload, cấu hình, nhận dạng nguồn và API query.

- [ ] `rg -n 'IndexSnapshot|LocalIndex|open_index_at|reload_indexes_with|IndexHandle|local_index|wiki_index' crates/mehh-search/src`. Kiểm mọi constructor, cfg, feature, đường inject và phiên port. Nếu có đường production trả `Some`, dừng xóa. `is_offline()` không phải index.
- [ ] Khi đã xác minh, giữ early error trước `retain(is_applicable)`. Bỏ tạo/đợi task index và merge rỗng trong `search_inner`. Giữ deadline engine, routing, retries, fallback, official lookup, embedding, order, explain. Chỉ bỏ `bounded_index_search`, `collect_index_answers`, `merge_index_hits`, `local_answers_suffice`, `blend_index_hits`, helper/type mất toàn bộ caller.
- [ ] Ghi mapping `local_index_diversity_keeps_order_and_exempts_single_host_indexes` → hành vi stub ở 2a nếu helper private thực sự mất. Không coi đó là coverage diversity tương đương. Nếu không có quyền bỏ test thuật toán, giữ nguyên phần liên quan và báo blocked.
- [ ] Chạy lại 2a, `L(mehh-search, orchestration_tests)`, `cargo test -p mehh-search --lib`, S. C: `refactor(search): remove unreachable embedded index scheduling`.

### Task 2c: Bỏ tham số private (sau 0a, không phụ thuộc scheduler)

**Files:** `S/results/mod.rs`. **Interfaces:** `fn distill_transfers(results: &mut Vec<SearchResult>)`.

- [ ] Tra `rg -n 'distill_transfers|query_terms' crates/mehh-search/src`. Chạy `L(mehh-search, transfer_, duplicate_)` trước sửa.
- [ ] Bỏ `_query_terms` ở định nghĩa và mọi call site kể cả test. Giữ query terms cho ranking. Chạy lại hai filter và S. C: `refactor(search): remove unused transfer argument`.

## Wave 3 — Gộp logic tương đương

### Task 3a: Accessor TOML (sau 0a)

**Files:** `S/settings.rs`, `S/engine/mod.rs`, tạo `S/settings/extra.rs`. **Interfaces:** `pub(crate) mod extra`; `opt_str<'a>(table: &'a toml::Table, key: &str) -> Option<&'a str>`; cùng hai đối số cho `opt_bool`, `opt_i64`, `opt_f64`, `opt_str_list` trả `Option<bool>`, `Option<i64>`, `Option<f64>`, `Vec<String>`.

- [ ] Thêm `cleanup_extra_parity` cho `EngineConfig` và `EngineMeta::from_config`. Kiểm key thiếu, sai kiểu, float, bool, chuỗi, mảng hỗn hợp. `assert_eq!(cfg.opt_f64("n"), Some(7.0))` khi n là integer 7; list chỉ lấy string đúng thứ tự. Chạy `L(mehh-search, cleanup_extra_parity, settings::)`.
- [ ] Chuyển thân chung vào extra, giữ cả hai bộ method public. Không sửa merge, defaults, profile, validation hay warning compatibility. Chạy lại filter, S, D. C: `refactor(search): share typed engine option accessors`.

### Task 3b: Hấp thụ metadata (sau 2c)

**Files:** `S/results/mod.rs`. **Interfaces:** `fn absorb_sources(winner: &mut SearchResult, loser: &mut SearchResult)` chỉ sau quyết định swap.

- [ ] `cleanup_absorb_preserves_order`: tạo ba bản sao, score bằng rồi cao hơn, engine trùng, nguồn kế thừa. Kiểm `assert_eq!(winner.engines.len(), winner.positions.len())`, từng cặp đúng thứ tự, URL/date/thumbnail của winner, nguồn không tự trỏ. Chạy `L(mehh-search, cleanup_absorb_, transfer_, the_absorbed_side_, title_numbers_)`.
- [ ] Gộp thao tác ghi `title | url`, nối nguồn kế thừa chưa có và zip engine/position. Giữ tiêu chí riêng của hai hàm; tie không swap. Chỉ bỏ tính lại title nếu chứng minh cùng bucket sau mọi swap, không bỏ kiểm tra số phiên bản. Chạy lại filter và S. C: `refactor(search): share absorbed result provenance`.

### Task 3c: Tính 4-gram khi có cặp (sau 3b và 0b)

**Files:** `S/results/mod.rs`. **Interfaces:** giữ `body_grams(&str) -> Option<BTreeSet<String>>`; cache theo index với trạng thái `Pending`, `TooShort`, `Ready(BTreeSet<String>)`.

- [ ] `cleanup_grams_singletons` đếm cục bộ số lần gọi: 100 bucket đơn phải `assert_eq!(calls, 0)`. `cleanup_grams_swap` kiểm 79/80 ký tự sau normalize, host mobile, Dice đúng 0.9, tie, ba bản sao liên tiếp sau swap. Chạy `L(mehh-search, cleanup_grams_)` thấy singleton đỏ.
- [ ] Chỉ tính khi bucket đã có đại diện; cache cả snippet ngắn, không merge chúng. Khi candidate thắng, chuyển cache cùng winner, không clone tập. Giữ `None` hợp lệ. Chạy lại filter, `L(mehh-search, results::)`, S và đo 0b. C: `perf(search): defer snippet grams until bucket collision`.

### Task 3d: Restore và delete theo pha (sau 1c–e)

**Files:** `U/undo_edit.rs`. **Interfaces:** giữ `execute_transaction_undo_phase2(prepared: &[PreparedUndoOp]) -> Result<(), String>` async, `record_write_rollback`, `delete_checked_target`.

- [ ] `cleanup_undo_pass_order`: fixture restore và move chung key, lỗi sau lần ghi đầu, lỗi rollback, case-only, readonly và oversized. Kiểm bytes, permission, thứ tự, parent tạo mới, transaction còn khi lỗi. Chạy `L(mehh-tools, cleanup_undo_pass_order, undo_last_transaction_, rollback)` trước sửa.
- [ ] Dùng match lấy cùng bộ tham chiếu path/expected/key/pre_bytes/prev_disk/permissions cho restore thường và move khác path. Chỉ ghi log sau ghi thành công. Giữ case-only ở pass riêng. Duyệt delete hai lần theo `[false, true]` của oversized, giữ thứ tự và bỏ qua restored key. Không thêm điểm hủy sau ghi đầu.
- [ ] Chạy lại filter và U. C: `refactor(undo): unify restore and ordered deletion passes`.

### Task 3e: Timeout MCP (sau 0a)

**Files:** `M/client.rs`. **Interfaces:** `fn timeout_error(total: bool, idle: Duration, maximum: Duration) -> anyhow::Error`; quyết định sent, notify_cancel và deadline vẫn ở `request_with_options`.

- [ ] `cleanup_timeout_notifications`: fake transport chặn send, initialize, request đã gửi và progress không dứt. Kiểm lần lượt 0, 0, 1, 1 cancel cho timeout; không còn pending/progress. So nguyên văn thông báo cũ cho idle/total và reason. Chạy `L(mehh-mcp, cleanup_timeout_, test_request_timeout_covers_send_phase, timeout_on_initialize_, max_total_timeout_, cancelled_request_)`.
- [ ] Dùng chung tạo lỗi cho hai nhánh deadline và progress chạm total. Không thay vòng select, thời điểm set sent, phân loại cancel, reset deadline hoặc Drop guard. Chạy lại filter và M. C: `refactor(mcp): share timeout formatting without changing cancellation`.

### Task 3f: Registry và projection MCP (sau 0a)

**Files:** `M/tool_adapter.rs`. **Interfaces:** `async fn lookup_server(registry: &McpServerRegistry, name: &str) -> Result<Arc<McpClient>, String>`; giữ callback `Fn(&str, &serde_json::Value) -> Option<serde_json::Value>`.

- [ ] `cleanup_resource_projection`: single server có cursor, fan-out A thành công B lỗi, server không có, cursor null, URI ẩn, hủy giữa chừng. Kiểm `nextCursor` riêng so với `nextCursors` theo server, thứ tự, `errors`, schema, deny auto-approve, redaction. Chạy `L(mehh-mcp, cleanup_resource_, resource_, convert_mcp_result_, save_mcp_output_)`.
- [ ] Clone Arc dưới read lock rồi nhả trước await RPC. Gộp params và vòng project trong `execute_mcp_resource_list` bằng closure dùng ở cả hai nhánh. Giữ `buffered(..., 8)` và lỗi riêng. Chỉ chia sẻ MIME/decode khi cùng semantics; không hợp nhất cap text/image/disk, lỗi base64 hay quy tắc lưu file.
- [ ] Chạy lại filter và M. C: `refactor(mcp): share registry lookup and resource projection`.

## Wave 4 — TUI

### Task 4a: Chuẩn bị input (sau 1f)

**Files:** `A/interactive/events/{mod,input}.rs`, test `A/interactive/tests.rs`. **Interfaces:** giữ `drain_signals_before_input` async trả `(bool, bool)`. Dùng `fn prepare_editor_input(state: &mut InteractiveState, editor: &mut Editor, session: &AgentSession, tx: &tokio::sync::mpsc::UnboundedSender<AgentSignal>) -> (bool, bool)` trả restored/warmed, chỉ mượn session bất biến.

- [ ] `cleanup_input_approval_sequence`: đưa hai approval liên tiếp qua queue thật của fixture. Xen Mouse, Paste, Key trước frame đầu và dưới 250 ms. Kiểm từng yêu cầu được render trước input, draft không bị ghi đè, không gửi quyết định cũ. Chạy `L(mehh-coding-agent, cleanup_input_, zero_frame_and_250ms_, mouse_approval_click_, drain_signals_before_input_)`.
- [ ] Gộp phần restore và autocomplete sau drain. Giữ `mem::take` trước điều kiện selector/approval. Nếu approval mới chưa render, gọi `render_and_mark_approval` rồi `continue 'outer` ngay. Tách dispatch thuần sang `input.rs`; để await, batching scroll, deferred event, reconnect, turn persistence và terminal teardown ở loop. Không thay khác biệt warmed nếu 1f không chứng minh lỗi.
- [ ] Thử hotkey, lỗi terminal và hủy khi reconnect. Chạy lại filter, `L(mehh-coding-agent, interactive::)`, A, D. C: `refactor(tui): share input preparation before guarded dispatch`.

### Task 4b: Layout và navigation (sau 1f, 0b)

**Files:** `T/components/editor.rs`, `T/ansi.rs`, `T/components/editor/navigation.rs`. **Interfaces:** giữ `visual_wrap_chunks(&str, usize, usize) -> Vec<(usize, usize, usize)>` theo chỉ số char và indent; `wrap_text_with_ansi(&str, usize) -> Vec<String>` giữ ANSI.

- [ ] `cleanup_wrap_parity` so ranh giới dòng render và vị trí dọc với width 0/1/2/8/80, prefix dài, URL, space/tab, NFD Việt, ZWJ, CJK, paste marker. Kiểm hàng liên tục, không cắt grapheme, không mất style/hyperlink và paste atomic. Chạy `L(mehh-tui, cleanup_wrap_, cursor_up_down_, visual_wrap_chunks_, wrap_text_with_ansi_, paste_)`.
- [ ] Chỉ chia sẻ quyết định ngắt token nếu parity xanh; không chuyển byte offset ANSI thành char offset. Nếu khác, ghi input gây khác, không ép gộp. Chạy lại filter và 0b. C riêng nếu gộp: `refactor(tui): align word wrap decisions`.
- [ ] Chuyển `vertical_cursor_context` và `handle_cursor_navigation_key` sang navigation giữ signature, không di chuyển undo/paste. Chạy `cargo test -p mehh-tui --lib`, D. C: `refactor(editor): isolate vertical navigation`.

### Task 4c: Frame và cache (sau 0b, tuần tự với 4a nếu cùng test)

**Files:** `A/interactive/render.rs`, `A/interactive/render/{markdown,transcript,dock}.rs`, `A/interactive/tests.rs`. **Interfaces:** giữ `render_interactive_frame(&InteractiveState, &Editor, &AgentSession, usize, usize) -> Vec<String>` và vùng click.

- [ ] `cleanup_frame_cache_parity`: so frame lạnh/nóng sau resize, đổi theme, sửa giữa stream UTF-8, markdown chưa đóng và scroll anchor. Kiểm `assert_eq!(cached_rows, fresh_rows)` và vùng click, cursor, approval ở 60×20 và 12–15 hàng. Chạy `L(mehh-coding-agent, cleanup_frame_, incremental_streaming_, render_markdown_incremental_, scroll_anchor_, render_interactive_frame_)`.
- [ ] Tách lần lượt streaming/split/hash, `render_transcript_segments`, modal/dock. Giữ `compose_frame_with_regions` ở parent. Điều chỉnh `pub(super)` cũ để vẫn nhìn thấy trong interactive nhưng không rộng hơn. Không tự thêm cache bỏ qua transcript khi chưa có dữ liệu.
- [ ] Sau mỗi module chạy lại filter, A, D và đo 0b. C riêng từng module: `refactor(render): isolate markdown`, `refactor(render): isolate transcript`, `refactor(render): isolate dock`.

## Wave 5 — Tách theo vòng đời

### Task 5a: Reader, request và cleanup MCP (sau 3e)

**Files:** `M/client.rs`, tạo `M/client/{reader,request}.rs`. **Interfaces:** giữ chữ ký `connect_with_roots_and_timeout`, `request_with_options`, `close(&self) -> anyhow::Result<()>` async và `Drop` đồng bộ.

- [ ] `cleanup_client_teardown`: EOF sạch sau lỗi transport, close hai lần, Drop ngoài runtime sau khi kết thúc runtime thử nghiệm. Kiểm không panic, listener không báo hai lần, pending/progress trống, writer và handler được dọn theo từng đường. Chạy `L(mehh-mcp, cleanup_client_, duplicate_inflight_, test_dropped_request_, close_, test_clean_eof_, test_connect_failure_)`.
- [ ] Chuyển request, timeout và `PendingRequestGuard` sang request.rs. Chạy lại 3e, M, D. C: `refactor(mcp): isolate outgoing request lifecycle`.
- [ ] Chuyển dispatch reader và `IncomingRequestGuard` sang reader.rs. Giữ thứ tự đăng ký ID, token, spawn, drain và close. Không giữ lock qua await, không gọi close async từ Drop. Kiểm cancel khi handler chưa thoát. Chạy lại filter, `cargo test -p mehh-mcp --lib`, M, D. C: `refactor(mcp): isolate inbound message handling`.

### Task 5b: Tách undo, không đổi thứ tự lock (sau 3d)

**Files:** `U/undo_edit.rs`, tạo `U/undo_edit/{store,prepare,rollback,diff}.rs`. **Interfaces:** public path cũ cho `EditUndoStore`, `FileSnapshot`, `UndoOp`, `TransactionUndoReport`; giữ contract giữa 1c, 1d, 1e và 3d.

- [ ] Chạy `L(mehh-tools, undo_edit::, rollback, apply_patch)` và U. Khóa `cleanup_undo_diff_inputs`: UTF-8, binary, đúng 4 MiB và +1 byte, move hai đường dẫn. Kiểm marker `(binary content)` và `(file exceeded diff size limit)`.
- [ ] Chuyển `EditUndoStoreInner` và accounting sang store; `SnapshotBudget`, kiểm target/drift sang prepare; các pass và log sang rollback; `build_transaction_undo_diff(Vec<PreparedUndoOp>)` sang diff, giữ `spawn_blocking`. Mỗi lần chuyển đúng một module, không đổi visibility ngoài parent.
- [ ] Giữ điều phối trong `undo_last_transaction_cancellable`: lock queue → revalidate → prepare → check cancel → phase 2 → loại đúng transaction khi thành công → diff. Không giữ mutex history qua await. Không đổi semantics nếu diff lỗi sau ghi.
- [ ] Sau từng module chạy lại filter, U, D và `L(mehh-coding-agent, undo_revision_approval_aba)`. C riêng: `refactor(undo): isolate store`, `refactor(undo): isolate preparation`, `refactor(undo): isolate rollback`, `refactor(undo): isolate diff`.

### Task 5c: Quyền, ưu tiên và fail-closed (sau 0a, kiểm 1e khi tích hợp)

**Files:** `A/permissions.rs`, tạo `A/permissions/{normalize,store,evaluate}.rs`; đọc `A/tool_inspection.rs`, `crates/mehh-execpolicy/src/lib.rs`. **Interfaces:** giữ `evaluate_with_targets_for_mode(&self, ctx: &ToolInspectionContext, extracted: &crate::tool_inspection::ExtractedTargets, auto_mode: bool) -> Option<InspectionVerdict>`.

- [ ] Thêm `cleanup_permission_matrix` dạng bảng: workspace/global/session × wildcard/prefix/exact × Allow/AskBefore/NeverAllow. Bổ sung mode auto, dialect, shell nối lệnh hoặc không parse, URL boundary/query, path/glob không resolve, symlink, nhiều target và file hỏng. Khóa từng verdict cùng reason/preview từ fixture gốc. Hard deny không hạ thành prompt; lỗi store phải Deny.
- [ ] Chạy `L(mehh-coding-agent, cleanup_permission_matrix, permissions::, test_never_allow_rule_beats_outside_cwd_approval)` và A trước sửa.
- [ ] Đối chiếu `evaluate_rule_slice` và `evaluate_inner`: chỉ mang `PrefixEval` theo đúng rule thắng, command, dialect và lượt đánh giá. Không cache giữa request, không tính trước nhánh không cần. Nếu không chứng minh trùng, giữ phép kiểm cũ. Chạy lại filter và A. C riêng nếu có: `refactor(permissions): reuse winning rule evaluation`.
- [ ] Chuyển lần lượt normalize path/URL, load/persist/validate store, đánh giá rule. Không đổi thứ tự chọn rule hay `mehh-execpolicy`. Mỗi module chạy lại filter, A, D. C riêng: `refactor(permissions): isolate normalization`, `refactor(permissions): isolate store`, `refactor(permissions): isolate evaluation`.

## Wave 6 — Các ranh giới còn lại và test

### Task 6a: Search orchestration (sau 2b, 3a–c)

**Files:** `S/aggregator.rs`, tạo `S/aggregator/{selection,execution}.rs`. **Interfaces:** giữ `select_engines(&self, request: &SearchRequest) -> Vec<EngineHandle>` và `search_inner(&self, request: SearchRequest) -> SearchResponse` async.

- [ ] Chạy `L(mehh-search, orchestration_tests, cleanup_index_, site_retry_, deep_pages_, explanations_, embedding_)`. Khóa URL, thứ tự, weight, lỗi, số request, timeout và fallback bằng fake engine, không so thời gian tường chính xác.
- [ ] Tách chọn engine/route và chạy engine theo deadline. Giữ hợp nhất, retry và explain ở parent. Không thay phạm vi panic isolation, plugin, trạng thái health hoặc thứ tự các nguồn. Sau từng module chạy lại filter, S, D. C riêng: `refactor(search): isolate engine selection`, `refactor(search): isolate engine execution`.

### Task 6b: Fetch thủ công và cache (sau 0a, độc lập 2b)

**Files:** `S/fetch/direct.rs`, `crates/mehh-search/tests/redirect_policy.rs`, tạo `S/fetch/direct/cache.rs`; đọc `S/fetch/mod.rs`. **Interfaces:** giữ `PageReader::from_settings`, `with_source`, `PageSource`, DNS resolver, manual redirect production.

- [ ] `rg -n 'public_client_with_redirects|public_client_with_resolver|public_client\(' crates/mehh-search`. Lập bảng test cũ → case qua PageReader thật, dùng resolver/transport fixture hiện có. `cleanup_redirect_manual_hops`: deny tại hop giữa phải có `assert_eq!(denied_contacts, 0)` kể cả robots. Kiểm redirect loop, timeout, cache epoch, DNS riêng/hỗn hợp, body limit, final URL, proxy và injection.
- [ ] Chạy `L(mehh-search, cleanup_redirect_, cross_origin_redirect_, robots_redirect_, configured_body_limit_, dns_answers_, external_sources_, cached_redirect)`, S. Không thay test DNS độc lập bằng mock bỏ qua resolver.
- [ ] Chỉ nếu mọi caller `automatic_redirects=true` thuộc test và có coverage tương đương mới bỏ cờ và nhánh tự động. Production giữ `reqwest::redirect::Policy::none()`. Nếu không đủ bằng chứng giữ nguyên. Chạy lại filter, S, G. C riêng: `refactor(fetch): retire test-only automatic redirects`.
- [ ] Chuyển cache policy, epoch và chuyển đổi served page vào cache.rs. Giữ revalidation, `fetch_robots`, `fetch_served`, policy từng hop và giới hạn bytes ở luồng thật. Chạy lại filter, `cargo test -p mehh-search --lib`, S, D. C: `refactor(fetch): isolate cache state and conversions`.

### Task 6c: Đưa test dài ra ngoài, mỗi dòng một commit (sau nhánh tương ứng)

**Files và interfaces:** đường dẫn module test Rust giữ nguyên. Chỉ đổi `#[cfg(test)] mod tên { … }` thành `#[cfg(test)] mod tên;` và chuyển thân sang file bên dưới. Nếu có attribute khác, giữ nguyên. Không chuyển test ngắn của events/render chỉ để giảm LOC.

| File gốc | Tạo | Điều kiện | Kiểm thêm |
|---|---|---|---|
| `A/permissions.rs` | `A/permissions/tests.rs` | 5c | A |
| `U/undo_edit.rs` | `U/undo_edit/tests.rs` | 5b | U |
| `M/client.rs` | `M/client/client_tests.rs` | 5a | M |
| `M/tool_adapter.rs` | `M/tool_adapter/tests.rs` | 3f | M |
| `T/components/editor.rs` | `T/components/editor/tests.rs` | 4b | `L(mehh-tui, editor::)` |
| `S/aggregator.rs` | `S/aggregator/orchestration_tests.rs` | 6a | S |
| `S/settings.rs` | `S/settings/tests.rs` | 3a | S |
| `S/results/mod.rs` | `S/results/tests.rs` | 3c | S |
| `S/fetch/direct.rs` | `S/fetch/direct/tests.rs` | 6b | S |

- [ ] Chụp `--list` và `--ignored --list` ngay trước mỗi lần chuyển. Kiểm `include_str!`, `include_bytes!`, `file!`, fixture path và module con. Không ghi đè đích có sẵn.
- [ ] Chuyển nguyên thân, không sửa assertion hoặc thêm test trong commit di chuyển. So danh sách đã sắp xếp theo tên đầy đủ; chênh lệch phải rỗng. Chạy `cargo test -p crate --lib`, cổng theo bảng và D. C: `test(<crate>): move <module> tests without behavior changes` với đúng tên ở dòng tương ứng.

## Wave 7 — Nghiệm thu

### Task 7a: Ma trận kiểm tra (cũng dùng ở 0a trước khi có test mới)

**Files:** tất cả file đã chạm và các test tích hợp trong bảng cổng. **Interfaces:** bảng `SHA | OS | command | exit | pass/fail/ignored | log | khác BASE`.

- [ ] Chạy từng lệnh dưới đây, thay `crate` lần lượt bằng `mehh-search`, `mehh-tools`, `mehh-tui`, `mehh-coding-agent`, `mehh-mcp`, `mehh-cli` sau khi xác nhận target. Không truyền cả danh sách trong một lần.

```text
cargo check -p crate
cargo clippy --no-deps -p crate
cargo test -p crate --lib
cargo check -p mehh-cli --bin mehh
cargo clippy --no-deps -p mehh-cli --bin mehh
cargo test -p mehh-cli --bin mehh
```

- [ ] Ba dòng CLI cuối chỉ chạy một lần mỗi OS. Nếu exe khóa, dùng `--target-dir` riêng trong `%TEMP%` rồi dọn đúng thư mục mình tạo. ICE: thử lại với `CARGO_INCREMENTAL=0`, lưu cả hai log.
- [ ] Chạy U, S, A, M, G. Chạy đích danh test đổi model ở 1a và bootstrap ở 1b trên cả hai mốc. Chỉ ở mốc sau chạy thêm `cleanup_rebuild_subagent_slots_agree` và mọi filter mới của task đã thực thi. Kiểm cả readonly/case-only Windows và symlink/permission Unix; nếu thiếu OS, ghi blocked.
- [ ] So fail/ignored/warning với 0a từng tên, không trừ số tổng. Lỗi nền không được tính pass. Không kết thúc nếu còn regression hoặc lỗi chưa giải thích.

### Task 7b: Số đo, review và bàn giao (sau 7a và mọi nhánh bắt buộc)

**Files:** diff `BASE..HEAD`, dữ liệu 0b, log 7a. **Interfaces:** báo cáo có bằng chứng từng nhánh, không thêm mã đo vào production.

- [ ] Chạy lại 0b cùng máy, toolchain, profile, fixture, số luồng. Nếu median hoặc p95 tăng hơn 10%, lặp lại và điều tra trước khi nhận tối ưu. Không kết luận nhanh hơn khi thiếu mẫu. Báo đỉnh payload, capacity, số lần dựng grams và số revision tách khỏi RSS.
- [ ] Chạy `git diff --check <BASE> HEAD`, `git diff --stat --find-renames <BASE> HEAD`, `git log --oneline <BASE>..HEAD`. Báo LOC production/test kể cả file con, hàm dài nhất, logic trùng đã bỏ, API giữ lại, mapping test thay thế. Không tính chuyển file là xóa.
- [ ] Yêu cầu review bằng SHA đầu/cuối, spec, plan và log. Nếu có subagent, chia reviewer độc lập: undo/approval; search/network; session/TUI; MCP/permissions. Không truyền lịch sử phiên. Nếu thiếu công cụ, ghi tự review và xin reviewer ngoài trước khi nhận đã review độc lập. Xử lý Critical/Important và chạy lại cổng liên quan.
- [ ] So lại với nhánh đích để tránh áp đè thay đổi phiên khác. Báo mục hoàn thành, giữ nguyên có lý do, blocked, phạm vi chưa kiểm và lệnh chạy lại. Nếu cần đảo thay đổi, xin phép và chỉ đảo commit riêng; không reset, stash hay clean checkout chung. Không merge hoặc push tự động.
