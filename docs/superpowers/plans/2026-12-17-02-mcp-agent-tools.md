# Parts 4–6 — MCP, AgentSession và công cụ Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Khắc phục chín phát hiện về quyền, phục hồi lượt chạy, MCP và công cụ.

**Architecture:** Kiểm tra quyền tại điểm hợp nhất cấu hình và trước khi gọi classifier. Giữ quyền sở hữu cancellation ở lượt chạy ngoài cùng. Tái sử dụng cơ chế hàng đợi, cache và so sánh đường dẫn hiện có.

**Tech Stack:** Rust, Tokio, serde_json, Cargo.

**Spec:** [Đặc tả chung, mục B](../specs/2026-12-17-audit-remediation.md)

## Global Constraints

- Chỉ sửa B1–B9. Không đổi giao thức MCP, provider API hay thêm tính năng mới.
- Mốc kiểm chứng `6547a55`. Từ root chạy `git rev-parse --short HEAD` và `git status --short`. Khi HEAD khác, dùng `git diff 6547a55 HEAD -- <file của task>` và đọc lại caller, fixture, chữ ký trước khi áp dụng. Không sửa file bẩn ngoài phạm vi.
- Trước bàn giao chạy `cargo test -p mehh-cli --test workspace_guardrails` và `cargo test -p mehh-cli --test anti_drift_guardrails`. Mỗi suite phải chạy ít nhất một test và có 0 failed. Nếu cần tránh binary CLI đang khóa, dùng các lệnh standalone dưới đây trong phiên PowerShell 5.1 riêng từ root. Bản standalone của anti-drift cần `serde_json` đã build cùng toolchain. Nếu thiếu rlib tương thích, dùng hai lệnh Cargo với `--target-dir` tạm riêng theo AGENTS.md.

```powershell
$env:CARGO_MANIFEST_DIR = (Resolve-Path crates/mehh-cli).Path
$out = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))
$deps = (Resolve-Path target/debug/deps).Path
$json = Get-ChildItem -LiteralPath $deps -Filter 'libserde_json-*.rlib' | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (!$json) { throw 'Missing serde_json rlib' }
rustc --edition 2021 --test crates/mehh-cli/tests/workspace_guardrails.rs -o "$out/workspace.exe"
if ($LASTEXITCODE) { throw 'workspace compile' }
& "$out/workspace.exe"
if ($LASTEXITCODE) { throw 'workspace tests' }
rustc --edition 2021 --test crates/mehh-cli/tests/anti_drift_guardrails.rs -L "dependency=$deps" --extern "serde_json=$($json.FullName)" -o "$out/drift.exe"
if ($LASTEXITCODE) { throw 'anti-drift compile' }
& "$out/drift.exe"
if ($LASTEXITCODE) { throw 'anti-drift tests' }
```

Dọn riêng thư mục tạm vừa tạo sau khi đối chiếu đường dẫn. Mốc kiểm chứng có 27 test workspace và 20 test anti-drift.

- Đường dẫn dưới đây tính từ root. Thực hiện B3 trước B4. Các task khác độc lập, tránh sửa đồng thời cùng file.
- Dùng fastsh, grep caller trước khi sửa policy hoặc chữ ký. Không thêm dependency, đổi wire format, chạy release hay toàn workspace.
- Dùng fixture local, thư mục tạm và ENV_MUTEX/ENV_LOCK theo AGENTS.md. Không gọi provider thật. Mỗi task chạy đúng test lọc và kiểm tra có test được chạy.
- Trước mỗi commit, chạy lại lệnh đỏ, rồi `cargo test -p <crate> --lib` và `cargo clippy --no-deps -p <crate> --all-targets -- -D warnings` trên crate của task. Chỉ stage hunk thuộc task bằng `git add -p`.

## Review Focus

1. B1 cho phép đổi mô tả của server có credentials.
2. B2 tính cả byte UTF-8 và ký tự JSON escape ở đúng ngưỡng.
3. B3 hủy lúc lưu prefix phải ngăn retry.
4. B4 bảo toàn ảnh, checklist và biên UTF-8.
5. B8 spill đã bị dọn phải được tạo lại sau kiểm tra quyền.

---

## Bản đồ file

- `crates/mehh-mcp/src/` quản lý merge và phản hồi RPC (B1, B7).
- `crates/mehh-coding-agent/src/agent_session/` quản lý classifier, retry, compaction và reload (B2–B5).
- `crates/mehh-tools/src/` quản lý ví dụ, web fetch và index (B6, B8–B9).

Các đoạn Rust là assertion trong fixture được chỉ định. Mỗi lệnh commit áp dụng sau khi kiểm tra diff staged.

### Task 1: B1 — Giữ ranh giới override MCP

**Files:** Sửa và test `crates/mehh-mcp/src/config.rs`.

**Interfaces:** Giữ `load_mcp_configs_from_paths(global_path: Option<&Path>, cwd: &Path, trusted: bool) -> anyhow::Result<HashMap<String, McpServerConfig>>`.

- [ ] **1.** Viết `b1_protected_override` với hai file JSON tạm. Lặp server global có DangerFullAccess, secret giả hoặc cwd ngoài workspace. Với mỗi server thử riêng command, args, env và cwd con hợp lệ. Đặt `load` là closure gọi loader trên hai file, ghi lại local file giữa các nhóm.

```rust
assert!(load(true).is_err());
assert_eq!(load(false).unwrap()["demo"].command, original.command);
// Chỉ đổi description, sau đó thử tắt và bật lại server được bảo vệ.
assert!(description_only.is_ok());
assert_eq!(disabled.unwrap()["demo"].enabled, Some(false));
assert!(reenable_from_disabled.is_err());
// Đối chứng, ghi lại server thường disabled ở global, chỉ bật qua local.
assert!(load(true).is_ok());
```

- [ ] **2.** `cargo test -p mehh-mcp --lib b1_protected_override` phải đỏ với cwd hoặc DangerFullAccess.
- [ ] **3.** Trong Entry::Occupied thêm DangerFullAccess vào điều kiện bảo vệ và `local_cfg.cwd.is_some()` vào nhóm thay đổi bị từ chối. Cập nhật thông báo, giữ validate_project_mcp_cwd, trusted gate và phép lấy policy chặt hơn ở runtime. Với server được bảo vệ, từ chối cả `entry.get().enabled == Some(false) && local_cfg.enabled == Some(true)`. Cho phép tắt hoặc chỉ sửa description.
- [ ] **4.** Chạy lại B1 và gate chung, tất cả xanh.
- [ ] **5.** `git commit -m "Protect privileged MCP execution settings during project merge"`

### Task 2: B2 — Classifier chỉ xét đủ JSON

**Files:** Sửa `crates/mehh-coding-agent/src/agent_session/mod.rs`, test `crates/mehh-coding-agent/src/agent_session/tests.rs`.

**Interfaces:** Giữ `async fn classify(&self, ctx: &ToolInspectionContext, transcript_intents: &[String], cancel: &CancellationToken) -> AutoClassifierDecision`.

- [ ] **1.** Viết `b2_classifier_json_budget` với auxiliary provider giả luôn trả ALLOW, đếm số request. Tạo map có một chuỗi chứa tiếng Việt và dấu nháy, đệm ASCII đến đúng kích thước serialized. Mỗi lượt reset counter.

```rust
assert_eq!(serde_json::to_vec(&ctx.args).unwrap().len(), size);
assert_eq!(matches!(decision, AutoClassifierDecision::RequireApproval { .. }), size > 1200);
assert_eq!(calls, usize::from(size <= 1200)); // 1199, 1200, 1201
```

- [ ] **2.** `cargo test -p mehh-coding-agent --lib b2_classifier_json_budget` đỏ ở 1201.
- [ ] **3.** Serialize một lần. Lỗi hoặc quá 1200 byte trả RequireApproval với lý do ngắn, không ghi args. Bỏ truncate, dùng nguyên JSON cho cả hai stage.
- [ ] **4.** Chạy lại B2 và gate chung, tất cả xanh.
- [ ] **5.** `git commit -m "Require approval for incomplete classifier inputs"`

### Task 3: B3 — Hủy xuyên suốt Case B

**Files:** Sửa `crates/mehh-coding-agent/src/agent_session/{prompt,mod}.rs`, test `crates/mehh-coding-agent/src/agent_session/tests.rs`.

**Interfaces:** Tách `async fn persist_prompt_messages(&mut self, new_messages: &[Message]) -> Result<()>`. Giữ `finish_prompt_async` cho kết thúc lượt và `try_overflow_compaction(&mut self) -> Result<bool>` async của B4.

- [ ] **1.** Viết `b3_cancel_case_b` theo fixture `prompt_content_overflow_after_non_tool_turn_preserves_prefix_via_case_b`. Trong mod.rs thêm riêng mỗi AgentSession `#[cfg(test)] persist_gate: Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>` mặc định None. RED đặt checkpoint take/send/await ngay **sau** khi finish_prompt_async xóa slot (prompt.rs:1320), GREEN chuyển cùng phần lưu sang persist_prompt_messages. Từ task điều khiển chờ tín hiệu, clone token tại slot đã chia sẻ, hủy nếu có rồi luôn thả gate trước assertion. Không giữ mutex qua await. Chạy riêng lượt hủy pre_cancel và lượt hủy khi provider đang compact. Dùng timeout 2 giây, các lượt hủy trước retry phải trả lỗi aborted và không tạo retry. Để lấy token cũ trong fixture pre_cancel, đặt thêm `#[cfg(test)] pre_cancel_tx: Option<tokio::sync::oneshot::Sender<CancellationToken>>` mặc định None trên AgentSession. Gửi clone ngay sau install_fresh, chỉ hủy clone đó khi tới persist_gate. Kiểm tra `assert_eq!(compaction_requests, 0);` cho hai lần hủy trong persist.

```rust
assert!(token_at_checkpoint.is_some());
assert!(result.is_err());
assert_eq!(retry_count, 0);
assert!(!session.is_active());
```

Riêng test hủy sau khi retry đã bắt đầu, chạy cả Case A và B, chỉ dừng trong `stream()` của fake provider ở request retry. Hủy qua slot lúc đó, thả provider rồi kiểm tra `assert_eq!(retry_count, 1); assert!(retry_token.is_cancelled()); assert_eq!(completed_tool_replays, 0);`. Không áp assertion retry_count bằng 0 cho hai lượt này.

- [ ] **2.** `cargo test -p mehh-coding-agent --lib b3_cancel_case_b` đỏ do slot rỗng khi lưu.
- [ ] **3.** Chuyển phần sau clear slot của finish vào hàm lưu. Case B gọi hàm lưu và kiểm tra `pre_cancel.is_cancelled() || turn_cancel.is_cancelled()` trước compact, clear_pending_context_prunes và trả Operation aborted nếu hủy. Guard bên trong mượn token hiện có. Giữ cleanup cuối lượt và vòng đời riêng của TUI.
- [ ] **4.** Chạy lại B3 và gate chung, kiểm tra fixture Case B thành công vẫn lưu prefix một lần.
- [ ] **5.** `git commit -m "Keep cancellation active while persisting overflow progress"`

### Task 4: B4 — Giới hạn theo ToolResult

**Files:** Sửa `crates/mehh-coding-agent/src/agent_session/compaction.rs`, `crates/mehh-coding-agent/src/interactive/events/signals.rs`, test `crates/mehh-coding-agent/src/agent_session/tests.rs`.

**Interfaces:** Giữ `pub async fn truncate_oversized_kept_tool_results_async(&mut self) -> Result<bool>` mặc định. Thêm `pub(crate) async fn truncate_kept_after_overflow(&mut self, compacted: bool) -> Result<bool>` dùng chung đường retry và TUI.

Hiện `signals.rs` gọi `session.truncate_oversized_kept_tool_results_async().await` ở bốn chỗ. L929/993 dùng `match` khi cả hai case đều không có prep, L1060/1108 dùng `let _ =` sau khi compact thành công. Giữ cách xử lý kết quả ở mỗi nơi.

- [ ] **1.** Viết `b4_multi_block_overflow` dựa trên test wave4a. Dùng window 65536, 20 block × 1500 byte, cả khi estimate thấp và cao. Thử riêng một block lớn, ảnh xen giữa, checklist cuối và văn bản đa byte. So sánh phần văn bản thường đã tính cả notice. Với estimate thấp tạo fixture kiểm tra `assert!(session.prepare_overflow_compaction().is_none());` trước retry. Đặt ảnh giữa T0/T1 và T18/T19, checklist ở T19. Dùng một fixture riêng 3500 byte thường + 2000 byte checklist hợp lệ.

```rust
assert!(session.try_overflow_compaction().await.unwrap());
assert!(ordinary_bytes <= 4000);
assert_eq!(images_after, images_before);
assert_eq!(notice_count, 1);
assert!(first_text < image1 && image1 < notice && notice < image2 && image2 < last_text);
assert!(!session.truncate_kept_after_overflow(false).await.unwrap()); // lần hai
assert!(!small_with_moim.truncate_kept_after_overflow(false).await.unwrap());
assert_eq!(moim_after, moim_before);
assert_eq!(edits_for_target, 1);
assert_eq!(reopened.build_context_messages(), persisted_projection);
```

- [ ] **2.** `cargo test -p mehh-coding-agent --lib b4_multi_block_overflow` đỏ vì không tạo edit.
- [ ] **3.** Gọi truncate_kept_after_overflow(false) ở hai nhánh không prep, (true) ở hai nhánh sau compact và (compacted) trong try_overflow_compaction. Hàm mặc định giữ ngưỡng estimate. Truyền `ignore_estimate: bool` xuống collector, chỉ true khi có overflow do provider và không compact được. Giữ retry limit và proactive prune.
  1. Tách trailing MOIM do hệ thống sinh hợp lệ ở text không rỗng cuối (dùng kiểm tra hiện có, tối đa 4096 byte). Chỉ cắt khi tổng byte văn bản thường vượt `cap = context_window.clamp(1024, 4000)`.
  2. Giữ prefix toàn dãy `cap / 2` byte từ đầu và suffix `cap / 4` từ cuối, làm tròn vào trong theo biên UTF-8. Dựng lại theo thứ tự block gốc, giữ từng ảnh ngay nơi gặp, chèn duy nhất một notice OverflowRecovery tại byte đầu bị bỏ, loại text bị cắt sạch. Gắn lại MOIM ở đoạn cuối hoặc block mới nếu không còn đuôi. Chỉ persist khi tổng byte giảm.
- [ ] **4.** Chạy lại B4, B3 và gate chung, tất cả xanh.
- [ ] **5.** `git commit -m "Bound kept tool output across blocks after provider overflow"`

### Task 5: B5 — Reload explicit Off

**Files:** Sửa `crates/mehh-coding-agent/src/agent_session/mod.rs`, test `crates/mehh-coding-agent/src/agent_session/tests.rs`.

**Interfaces:** Giữ `fn apply_prepared_reload(&mut self, prepared: PreparedReload, persist_epoch: u64)`.

- [ ] **1.** Viết `b5_reload_explicit_off` cho trusted session ban đầu Off ngầm định, gọi allow_session_domain, ghi cấu hình Off tường minh rồi reload hai lần. Đối chứng reload khi chưa đổi policy vẫn giữ domain. Đặt domain cũ `old.example.org`. Thêm hai đối chứng CLI chỉ cấp domain (không đặt network CLI), một chuyển từ Off ngầm định sang explicit Off, một khởi động explicit Off và reload không đổi.

```rust
assert_eq!(before.network, NetworkMode::Allowlist);
assert_eq!(session.sandbox_config_snapshot().network, NetworkMode::Off);
assert!(!session.network_auto_promoted_by_session);
session.allow_session_domain("new.example.org").unwrap();
assert_eq!(session.sandbox_config_snapshot().network, NetworkMode::Allowlist);
let domains = session.sandbox_config_snapshot().allowed_domains;
assert!(domains.iter().any(|s| s == "new.example.org"));
assert!(!domains.iter().any(|s| s == "old.example.org"));
assert!(cli_transition.cli_network_suppressed);
assert_eq!(cli_transition.sandbox_config_snapshot().network, NetworkMode::Off);
assert!(!cli_unchanged.cli_network_suppressed);
assert_eq!(cli_unchanged.sandbox_config_snapshot().network, NetworkMode::Allowlist);
```

- [ ] **2.** `cargo test -p mehh-coding-agent --lib b5_reload_explicit_off` đỏ khi tự bật lại.
- [ ] **3.** So sánh `settings.sandbox.as_ref().and_then(|s| s.network) == Some(NetworkMode::Off)` trước và sau gán prepared.settings. Dùng giá trị disk vì prev_base_explicit_net_off còn chịu CLI và ratchet. Mỗi reload có disk explicit Off xóa session_allowed_domains và network_auto_promoted_by_session. Chỉ khi disk mới chuyển sang explicit Off đặt cli_network_suppressed = true trước compute_base_sandbox_config(false, true). Giữ nguyên deny list, ratchet và CLI override tường minh. Giữ CLI domains cấu hình riêng, không trộn với các grant tạm đã thu hồi.
- [ ] **4.** Chạy lại B5 và gate chung, tất cả xanh.
- [ ] **5.** `git commit -m "Respect explicit network off after reload"`

### Task 6: B6 — Ví dụ anchor hợp lệ

**Files:** Sửa và test `crates/mehh-tools/src/edit.rs`.

**Interfaces:** `fn input_examples(&self) -> Vec<serde_json::Value>` dùng `core::text::parse_line_anchor(&str) -> Option<(usize, [u8; 2])>`.

- [ ] **1.** Viết `b6_edit_anchors`, đặt `ex` là ví dụ thứ hai của EditTool.

```rust
for (key, line) in [("startAnchor", 12), ("endAnchor", 14)] {
    assert_eq!(parse_line_anchor(ex[key].as_str().unwrap()).unwrap().0, line);
}
```

- [ ] **2.** `cargo test -p mehh-tools --lib b6_edit_anchors` đỏ vì parser trả None.
- [ ] **3.** Đổi ví dụ thành `12#ab`, `14#cd`, giữ parser.
- [ ] **4.** Chạy lại B6 và gate chung, tất cả xanh.
- [ ] **5.** `git commit -m "Use two-character line tags in edit examples"`

### Task 7: B7 — Trả permit khi writer nghẽn

**Files:** Sửa và test `crates/mehh-mcp/src/client.rs`.

**Interfaces:** Dùng `enqueue_response(&Sender<JsonRpcMessage>, JsonRpcResponse, &Arc<Semaphore>, &Arc<Mutex<Vec<ErrorListener>>>, &Arc<AtomicBool>)` với mpsc Tokio và mutex chuẩn.

- [ ] **1.** Viết `b7_stalled_writer` với transport giả giữ writer, làm đầy queue rồi trả Ok và Err từ handler. Dùng timeout 1 giây chờ request ID biến mất, thử tiếp request khác. Giải phóng transport cuối test. Dùng `#[cfg(test)] const RESPONSE_FALLBACK_TIMEOUT: Duration = Duration::from_millis(100);` và `#[cfg(not(test))]` giữ 5 giây, tương tự CANCEL_NOTIFY_TIMEOUT. Không cần Tokio test-util. Đợi listener bằng kênh có timeout 1 giây thay vì sleep, xác nhận cả hai kết quả handler đều trả permit.

```rust
assert!(cleanup_before_timeout.is_ok());
assert!(client.incoming_cancellation_tokens().is_empty());
assert!(next_handler_started);
// Sau khi hết RESPONSE_FALLBACK_TIMEOUT, trước khi nhả writer
assert!(listener_error_count > 0);
```

- [ ] **2.** `cargo test -p mehh-mcp --lib b7_stalled_writer` đỏ vì cleanup timeout.
- [ ] **3.** Clone các handle như ping, chuyển kết quả thành response rồi gọi enqueue_response một lần trong task. Giữ guard đến lúc enqueue, không giữ permit trong fallback. Bảo toàn semantics khi hủy ID đang xử lý.
- [ ] **4.** Chạy lại B7 và gate chung, gồm test fallback và reuse ID.
- [ ] **5.** `git commit -m "Bound custom MCP response queue waits"`

### Task 8: B8 — Tái sử dụng spill theo cache entry

**Files:** Sửa và test `crates/mehh-tools/src/web/fetch_tool.rs`, `crates/mehh-tools/src/web/output.rs`.

**Interfaces:** Thêm `spill: Arc<std::sync::Mutex<Option<PathBuf>>>` vào CachedFetchEntry. Thêm tham số cuối `spill: Option<Arc<std::sync::Mutex<Option<PathBuf>>>>` sau source_url của format_fetch_content_with_options_async và truyền xuyên suốt các nhánh ghi. Cập nhật format_fetch_content_with_intent_and_url_async trong output.rs và test caller trực tiếp dùng None. WebFetchTool chuyển Some với slot của entry.

- [ ] **1.** Viết `b8_reuse_spill` theo fixture web_fetch_caches_page, 30.000 ký tự ASCII với các heading và dòng xác định để vượt 20.000 cả byte lẫn ký tự. Lần đầu lấy map rồi gọi section và lines cùng URL/format. Xóa file fixture rồi gọi lại. Trên Unix thay file đã tạo lại bằng symlink tới sentinel trong fixture, gọi lại và xác nhận không đổi sentinel. Cuối cùng đổi mạng Off.

```rust
assert_eq!(section_path, initial_path);
assert_eq!(lines_path, initial_path);
assert!(recreated.is_file());
#[cfg(unix)]
{
    assert_ne!(after_link, recreated);
    assert!(std::fs::symlink_metadata(&after_link).unwrap().is_file());
    assert_eq!(std::fs::read(&sentinel).unwrap(), b"unchanged");
}
assert!(blocked.is_err());
```

- [ ] **2.** `cargo test -p mehh-tools --lib b8_reuse_spill` đỏ vì UUID khác.
- [ ] **3.** Tạo slot khi cache miss, chia sẻ qua clone, revalidate mọi URL trước hit. Chuyển xử lý đồng bộ của từng request (line range, section, chars().count(), structural map, intent và spill) vào một spawn_blocking nhận ownership của content và source_url_owned, không clone toàn trang ở lines/section. Giữ ngưỡng byte và ký tự hiện hành.
  - Trong blocking worker khóa slot chỉ lúc tìm hoặc ghi spill. Dùng `std::fs::symlink_metadata` trên thư mục spill hiện hành và file con trực tiếp, yêu cầu thư mục thật, file thường, không symlink/reparse point. Unix kiểm tra mode cả hai không có quyền group/world, uid file trùng uid thư mục như quy tắc tạo file. Không dùng Path::is_file() để tin cậy cache.
  - File thiếu hoặc không an toàn thì bỏ path cũ, không ghi theo link. Dùng write_spill_file_with_url để tạo file UUID mới bằng create_new, chỉ lưu path khi thành công, trả lỗi nếu thư mục không an toàn. Không giữ guard qua await.
- [ ] **4.** Chạy lại B8 và gate chung, kiểm tra các test intent và cleanup spill.
- [ ] **5.** `git commit -m "Reuse cached fetch spills and offload page scans"`

### Task 9: B9 — Dùng chung quy tắc đường dẫn index

**Files:** Sửa `crates/mehh-tools/src/core/context.rs`, `crates/mehh-tools/src/find.rs`, `crates/mehh-tools/src/analyze.rs`. Test trong hai tool.

**Interfaces:** Mở `pub(crate) fn relative_components_if_within(path: &Path, cwd: &Path) -> Option<String>`.

- [ ] **1.** Viết `b9_index_prefix` ở mỗi tool. Tách riêng phép tính prefix hiện có ở từng nhánh để test bằng path tổng hợp trước khi thay thế. Kiểm tra Windows verbatim, macOS đổi case root, Linux phân biệt hoa thường và đường dẫn cùng tiền tố khác thư mục. Dùng `#[cfg(windows)]` riêng cho `r"\\?\C:\Repo\Src"` với cwd `r"C:\repo"`. Dùng `/Repo/Src` với cwd `/repo` trên Unix, kiểm tra thêm `/repo2` không cùng thư mục.

```rust
assert_eq!(root_prefix.as_deref(), Some(""));
assert_eq!(mixed_prefix.as_deref(), if cfg!(any(windows,target_os="macos")) { Some("Src") } else { None });
assert!(sibling_prefix.is_none());
```

- [ ] **2.** `cargo test -p mehh-tools --lib b9_index_prefix` phải đỏ trên Windows/macOS với case mismatch. Linux là đối chứng, kết quả xanh ở đó không đóng task. Khi chưa chạy được hai nền tảng đích, ghi pending platform và chuyển test sang runner phù hợp. Chỉ hoãn sửa nếu test đúng nhánh vẫn không tái hiện trên cả hai hệ đích.
- [ ] **3.** Thay hai phép tính bằng helper chung, chuyển `.` thành prefix rỗng, giữ case của tail. Chuyển test prefix về context.rs dùng chung, xóa phần tách tạm. Giữ fallback khi None hoặc index lỗi.
- [ ] **4.** Chạy lại B9 và gate chung trên Windows/macOS và Linux. Ghi rõ nền tảng chưa chạy.
- [ ] **5.** `git commit -m "Normalize workspace index prefixes in find and repo map"`
