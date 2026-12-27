# Thiết kế khắc phục toàn bộ findings audit 2026-12-27

## Bối cảnh

Audit toàn bộ 310 file `.rs` (294.509 dòng, 12 crates) + config/CI/docs/landing
(giai đoạn review 2026-12-27) cho: không Critical ở prod path của 10/12 crates;
2 Critical (single-file undo mất drift-check; bench dry-run đốt receipt);
cụm Important có hệ thống (đệ quy parser không giới hạn, điểm chạm secret/trust,
lệch trạng thái im lặng, test vô dụng/silent-pass, dead pub API và logic trùng).

## Quyết định đã duyệt

- **Phạm vi:** toàn bộ findings — sản phẩm sạch và hoàn chỉnh nhất có thể,
  thà làm sạch từ đầu còn hơn để lại cồng kềnh.
- **Cách thực thi:** pha theo rủi ro SP1→SP6, mỗi pha có gate
  `cargo check`/`clippy --no-deps`/test liên quan xanh trước khi sang pha sau.
  Không big-bang, không cắt dọc theo crate.
- **Mức tương thích (phương án A):** cho phép phá vỡ API nội bộ và siết hành
  vi fail-closed khi cần — xóa/hạ dead pub API, đổi mặc định nguy hiểm,
  chặn đường ghi trái đặc tả. Không giữ shim tương thích cho snapshot/state cũ
  khi việc giữ shim làm mất tính fail-closed.
- **An toàn working tree:** repo đang dirty đa session; chỉ sửa file thuộc
  phạm vi pha hiện tại, không revert/reset/stash file của session khác,
  không commit thay người dùng.
- **Gitignore/docs:** xử lý trong SP6 (dumps, banner trạng thái, thu hẹp
  allow AGPL).

## SP1 — Mất dữ liệu & thao tác không đảo ngược

- `mehh-tools` undo: `StoredSnapshot::Existed/DidNotExist` thêm
  `post_hash: Option<[u8;32]>`, lấy từ `expected_post_hash`/`post_hash` của
  `UndoOp` khi `push_transaction` chuyển đổi (hiện bị rớt). Snapshot tạo qua
  `push_snapshot` (API cũ, chỉ test dùng trong prod) có `post_hash = None`.
- `execute_single_file` nhận `force` đã parse; khi `force=false` bắt buộc
  hash hiện tại khớp `post_hash` (thiếu hash = drift, chặn) trước khi
  restore/delete. `force=true` giữ ngữ nghĩa cưỡng bức như tx-undo.
- Bench: `authorize_final` chỉ chạy khi `--execute`; sửa test codify hành
  vi dry-run đốt receipt thành assert receipt không bị tiêu thụ.
- Test đỏ trước: file bị sửa ngoài sau edit → undo scope=file không force
  phải Err và file nguyên vẹn; created-file bị sửa → chặn delete;
  deleted-file bị tạo lại → chặn restore. Gate: undo tests + bench tests.

## SP2 — Depth-cap cho parser đệ quy

Thêm tham số độ sâu vào: `mehh-execpolicy` (`collect_balanced_parens`,
`best_effort_segments_for_dialect`, `consume_param_expansion`),
`mehh-coding-agent/tool_inspection.rs` (`extract_paren_subshell_str`,
`split_shell_segments_with_mode`), `mehh-search/engine` (`xml.rs`
`collect_descendants`, `xpath.rs` `xml_text`, cap tại `XmlDocument::parse`
như `MAX_XML_DEPTH=128` sẵn có ở `content/document.rs`). Vượt hạn: dừng
đệ quy, phần còn lại coi như literal/segment rỗng theo ngữ nghĩa từng parser
(ghi rõ khi implement). Kèm kiểm chứng 2 nghi ngờ: `emit_chunks`
(`content/chunker.rs:154`) và `hash_json_canonical`
(`tool_inspection.rs:2127`) — có đường tới được mới thêm cap tương ứng.

## SP3 — Secret & trust hardening

- `mehh-tools/core/shell.rs`: bỏ danh sách micro-path tự chế, dùng chung
  `context::is_protected_credential_name`.
- `mehh-coding-agent/src/auth.rs`: env fallback chỉ chấp nhận biến primary
  hoặc đúng prefix provider (bỏ chọn theo alphabet).
- `models_config.rs`: error không in `raw_url` nguyên văn (chỉ host/scheme
  đã redact).
- `mcp_manager.rs`: `connect_with_configs` mặc định `trusted=false`
  (hoặc xóa hẳn nếu không caller prod).
- `mehh-sandbox/net_proxy.rs`: kiểm `allowed_connect_ports` cho cả
  plain-HTTP (hoặc tách allowlist tối thiểu cho plain).
- Evaluator mode: schema/prompt không còn quảng cáo verification-only nếu
  vẫn cho shell tool — hoặc chặn lệnh ghi-file ở inspection cho evaluator.
  Quyết định tại plan SP3 dựa trên ngữ nghĩa sản phẩm của mode.

## SP4 — Correctness & durability

- `mehh-interactive`: gate `#[cfg(test)]` cho nhánh sync `Finished`
  (prod dùng `finish_turn_signal_async`), xử lý `Err` cho
  `truncate_kept_after_overflow` ở `signals.rs:1071,1119`.
- Ghi `ContextSavingsStats` sau khi apply/persist thành công
  (`agent_session/compaction.rs`, `prompt.rs`).
- `memory_skill.rs`: bọc read-modify-write trong `file_lock::with_file_lock`.
- `mehh-tools/core/fs.rs`: `sync_all` trước rename (đánh giá chi phí qua
  test liên quan; không đổi API).
- `web_research` hard deadline bằng `tokio::select!` như `run_search`;
  grep Count-mode bỏ alloc khi chỉ đếm.

## SP5 — Test integrity

- Sửa/xóa: test 0-assert (`test_default_provider_routing`), test governance
  không assert điều tuyên bố, test hotkey string-match, baseline pass rỗng
  (`results/quality.rs`), bench stub tự chứng (`retained_requests`).
- Security-parity: thêm bảng ground-truth `expected_allowed` thay equality.
- Silent-pass theo môi trường (symlink Windows, thiếu Python/`pdftotext`):
  skip phải tường minh và fail ở CI theo quy ước của từng crate.
- Bỏ sleep-test trong `mehh-mcp` bằng chờ channel; khóa serial cho
  `dc_micro_loop_counters`; assert truncation thật cho
  `wave4b_2_overflow_truncates_kept_tool_result`.

## SP6 — Cleanup, config & docs

- Xóa/hạ visibility dead pub API đã chứng minh 0 caller (version.rs,
  `normalize_for_fuzzy_match`, helper test-only trong prod...); gộp logic
  trùng có nguy cơ drift (compaction cap, MCP adapt ×4, bash/powershell,
  lexer guardrail, `is_http_url` ×10, verbatim-prefix hai crate).
- `deny.toml`: AGPL chuyển thành `exceptions` chỉ cho `mehh-search`;
  `.gitignore`: thêm `mehh_optimization_dump_parts/`, `*_dump_parts/`,
  `.env.*`; xóa dumps gốc repo đã ignored.
- `.agents`: hooks.json neo đường dẫn theo repo root; hook fail-closed khi
  crash; export script dùng `git diff HEAD` + untracked, chỉ xóa đúng
  pattern dump của chính nó.
- `landing`: gỡ 6 dep thừa + `icons.svg`, sửa `magic-card` hook có điều kiện.
- Docs: banner trạng thái cho plan/spec đã merge/thay thế; sửa
  README/SCOPE/OPTIMIZE_REPORT các claim đã lệch (số crate, provider, path
  hardcode). Thêm `cargo fmt --check` vào CI.

## Definition of done

- Mọi finding Critical/Important trong báo cáo audit đã sửa hoặc được
  đóng lại bằng test/bằng chứng đối chiếu mới.
- `cargo check` + `clippy --no-deps` + test liên quan xanh cho từng crate
  bị đụng (batch 1–2 crates/lượt); guardrails của `mehh-cli` chạy theo
  quy ước repo (chỉ `workspace_guardrails.rs` chạy standalone).
- Không còn test 0-assert/silent-pass mới; không thêm dead pub API.
- Diff chỉ nằm trong file thuộc phạm vi từng pha; file dirty của session
  khác được giữ nguyên.
