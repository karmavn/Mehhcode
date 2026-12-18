# Tính nhất quán của phiên và tác vụ nền (Parts 7–10) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Giữ đúng dữ liệu, quyền truy cập và trạng thái giao diện khi chuyển phiên, thu gọn context, đổi model hoặc hủy công việc.

**Architecture:** Sửa tại nơi cập nhật trạng thái trong `mehh-coding-agent`. Dùng lại bộ đọc MOIM, kiểu lý do chặn, phép ước tính và cơ chế lưu phiên hiện có. Không đổi schema.

**Tech Stack:** Rust, Tokio, serde_json, Cargo, fastsh.

**Spec:** [Đặc tả audit, mục C](../specs/2026-12-17-audit-remediation.md)

## Global Constraints

- Chỉ xử lý C1 và C4–C10. Không đổi auth, settings hoặc tái cấu trúc projection.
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

- Từ root, dùng fastsh. Đường dẫn trong Files tính từ `crates/mehh-coding-agent/src/`. Test cùng file trừ khi ghi riêng. Chỉ commit file đã rà diff và chỉ chứa thay đổi của task.
- Mỗi test mới có tên ghi bên dưới. Chạy lệnh RED trước khi sửa, chỉ chấp nhận thất bại do assertion mô tả. GREEN chạy lại đúng lệnh đó, yêu cầu ít nhất một test chạy và tất cả qua.
- Grep callers trước khi đổi type hoặc policy. Không thêm dependency, chạy release hay toàn workspace. Dùng `TempTestDir`, fake home và `.git`, khóa ENV_MUTEX khi đổi môi trường. Không giữ mutex đồng bộ qua await.
- #2 `AgentSession::set_permission_mode` ở `agent_session/mod.rs:1609` gán `self.settings.permission_mode` và xóa CLI override. #3 cùng khóa OS, async refresh sớm 60 giây, sync kiểm tra expiry thực. Không sửa hai mục này. Tách #11–12 thành dự án refactor sau khi có characterization tests.

## Review Focus

- Bản nhớ ở root không được lẫn vào phiên mới khi có hai file (#1).
- UTF-8 nhiều byte và checklist giữ lại không làm kết quả prune lớn hơn (#5).
- Chuyển model thất bại giữ ID trước đó (#7).
- Thư mục phiên dạng junction không được miễn kiểm tra đường dẫn (#9b).
- Một callback lỗi vẫn phải cho các callback khác hoàn tất (#10).

---

## File map

`interactive/commands/mod.rs` tạo handoff. `session/storage.rs` kiểm tra đường dẫn. `tool_inspection.rs` gắn lý do từ chối. `context_prune.rs` và `agent_session/prompt.rs` quản lý hàng đợi và lưu thay đổi. `compaction.rs` tính mức tiết kiệm. `interactive/state.rs` quản lý chỉ mục. `subagent/runner.rs` đồng bộ model. `post_edit_check.rs` và `file_complete.rs` thu hồi tài nguyên nền.

### Task 1: #1 Handoff

**Files:** `interactive/commands/mod.rs`, thêm `#[cfg(test)] mod handoff_tests` với `use super::*;` và `crate::TempTestDir` để gọi hàm private.

**Interfaces:** `collect_handoff_seed_async(&Path, bool, Option<String>) -> String (async)`

- [ ] **1. Test `handoff_uses_project_moim`** — Tạo MOIM.md chứa ROOT_ONLY và .mehh/MOIM.md chứa PROJECT_ONLY trong cwd tạm. Gọi hàm với note None, lần lượt trusted true và false, thu trusted_seed và untrusted_seed.

```rust
assert!(trusted_seed.contains("PROJECT_ONLY"));
assert!(!trusted_seed.contains("ROOT_ONLY"));
assert!(!untrusted_seed.contains("PROJECT_ONLY"));
// Ghi đè .mehh/MOIM.md lần lượt bằng "" và " \n\t", gọi lại với trusted=true.
assert!(!empty_seed.contains("## MOIM.md"));
assert!(!blank_seed.contains("## MOIM.md"));
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib handoff_uses_project_moim`
- [ ] **3. Sửa** — Trong spawn_blocking dùng `crate::todo::read_bounded_moim(&cwd_owned).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())`. Giữ mức tối đa 8 KiB theo biên UTF-8 và nhánh untrusted. Giữ nguyên features, progress, git.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib handoff_uses_project_moim` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix handoff_uses_project_moim" -- crates/mehh-coding-agent/src/interactive/commands/mod.rs`

### Task 2: #9b Kiểm tra thư mục phiên

**Files:** `session/storage.rs`, test trong module hiện có `session/tests.rs` với `crate::TempTestDir`.

**Interfaces:** `SessionManager::open_session_checked(&Path, &Path, Option<&Path>, &mehh_tools::core::context::PathPolicy, bool) -> anyhow::Result<Self>`

- [ ] **1. Test `session_link_requires_path_policy`** — Tạo JSONL hợp lệ ngoài WorkspaceOnly, trỏ active_session_dir qua symlink thư mục Unix hoặc junction Windows. Mở qua link và mở file thật với active dir thật làm đối chứng.

```rust
assert!(via_link.is_err());
assert!(via_real_dir.is_ok());
// Active là link, link/ hoặc link/. với file thật. Sau đó active thật, file qua link/./a.jsonl.
assert!(linked_inputs.iter().all(|r| r.is_err()));
// child/../a.jsonl qua parent có thật ngoài workspace không được miễn policy.
assert!(via_parent_dir.is_err());
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib session_link_requires_path_policy`
- [ ] **3. Sửa** — Với parent của resolved và từng thư mục default/active, từ chối ngoại lệ cho candidate chứa `Component::ParentDir`. Dựng lại PathBuf từ components bỏ CurDir và dấu phân cách cuối, giữ prefix/root. Yêu cầu `symlink_metadata` thành công, là thư mục và `!crate::skills::is_link_metadata(&meta)` trước khi canonicalize so khớp. Nếu không đủ điều kiện, dùng PathPolicy và protected path trên đường dẫn ban đầu. Giữ chặn agent dir trước ngoại lệ.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib session_link_requires_path_policy` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix session_link_requires_path_policy" -- crates/mehh-coding-agent/src/session/storage.rs crates/mehh-coding-agent/src/session/tests.rs`

### Task 3: #9a Telemetry

**Files:** `tool_inspection.rs`

**Interfaces:** `inspect_and_authorize_cancellable_with_transcript(&self, &ToolInspectionContext, Option<&dyn ApprovalHandler>, &CancellationToken, &[String]) -> mehh_agent::BeforeToolCallResult (async)`

- [ ] **1. Test `classifier_deny_has_security_kind`** — Dùng fixture FlagEgressClassifier của test auto_mode_classifier_when_enabled, thay classifier giả trả Deny với reason policy cho ctx qua kiểm tra tĩnh. Gọi với handler None.

```rust
assert!(out.block);
assert_eq!(out.reason.as_deref(), Some("policy"));
assert_eq!(out.details.unwrap()[BLOCK_KIND_DETAIL_KEY], "security");
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib classifier_deny_has_security_kind`
- [ ] **3. Sửa** — Đổi binding deny_kind thành mut. Chỉ ở nhánh AutoClassifierDecision::Deny gán Some(DenialKind::Security). Không đổi đánh dấu repetition hay permission.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib classifier_deny_has_security_kind` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix classifier_deny_has_security_kind" -- crates/mehh-coding-agent/src/tool_inspection.rs`

### Task 4: #5 Prune theo ID

**Files:** `context_prune.rs`, `agent_session/prompt.rs`, test lưu phiên trong `agent_session/tests.rs`. Trước khi đổi struct public chạy `rg -n 'PrunableToolResultSummary|PendingContextPrune' crates` và cập nhật mọi literal.

**Interfaces:** `ContextPruneState::apply_pending_in_memory(&self, &mut [Message]) -> (bool, usize, usize)`

- [ ] **1. Test `prune_unique_shrinking_targets`** — Theo fixture inspect_and_prune_preserve_images_and_working_checklist, gửi cùng batch gồm ID a (1.000 byte ASCII) hai lần, b (short), c (đã prune), d (checklist dài kèm một chữ). Dùng summary ok cho a và 400 chữ 界 cho b, c, d. Đọc details và so d sau apply lẫn sau reload.

```rust
assert_eq!(details["queued"], 1);
assert_eq!(details["originalBytes"], 1000);
assert_eq!(after_d, before_d);
assert_eq!(reloaded_d, before_d);

// Subtest prune_unique_shrinking_targets_stale_pending trong agent_session/tests.rs.
// Session tạm có tool call và result d ngắn. Chèn trực tiếp cùng item vào hai queue.
let stale = crate::context_prune::PendingContextPrune { tool_call_id: "d".into(), summary: "界".repeat(400), original_bytes: 4096 };
let applied = {
    let mut state = mehh_ai::lock_recover(&session.context_prune_state);
    state.pending_in_memory.push(stale.clone());
    state.pending_to_persist.push(stale);
    state.apply_pending_in_memory(&mut messages)
};
session.finish_prompt_async(&[]).await.unwrap();
// Mở lại JSONL để đếm ContextEdit và đọc d.
assert_eq!(applied, (false, 0, 0));
assert_eq!(messages, original_messages);
assert_eq!(context_edit_count_after_reload, context_edit_count_before);
assert_eq!(reloaded_text_d, original_text_d);
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib prune_unique_shrinking_targets`
- [ ] **3. Sửa** — Validate toàn batch trước enqueue, giữ summary đầu mỗi ID. Khi refresh_live_from_messages lưu thêm `stub_overhead_bytes: usize` vào PrunableToolResultSummary bằng `extract_trailing_generated_moim(&tr.content).map_or(0, |s| s.len() + 2)`. Skip already_pruned hoặc overhead + prune_stub(summary đã clip 400 ký tự).len() >= size_bytes. Chỉ cộng ID đã chọn. Kiểm lại sent < raw ở apply và persist. Giữ ảnh, checklist và atomicity.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib prune_unique_shrinking_targets` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix prune_unique_shrinking_targets" -- crates/mehh-coding-agent/src/context_prune.rs crates/mehh-coding-agent/src/agent_session/prompt.rs crates/mehh-coding-agent/src/agent_session/tests.rs`

### Task 5: #8 Ước tính masking

**Files:** `compaction.rs`

**Interfaces:** `plan_epoch_observation_masking(&[&SessionEntry]) -> Vec<PlannedContextEdit>`

- [ ] **1. Test `epoch_mask_counts_chars`** — Dùng fixture mk_tr_img của test epoch hiện tại với read cũ rồi edit thành công. Chỉ một ứng viên. Thử hai nội dung lần lượt 6.000 và 17.000 chữ 界.

```rust
assert!(small.is_empty());
assert_eq!(large.len(), 1);
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib epoch_mask_counts_chars`
- [ ] **3. Sửa** — Cộng chênh lệch `estimate_chars_tokens` trước/sau trên tổng chars().count() các block text của từng edit thực sự nhận, dùng saturating_sub. Giữ ngưỡng 4.000 token và raw_bytes/sent_bytes trong telemetry.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib epoch_mask_counts_chars` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix epoch_mask_counts_chars" -- crates/mehh-coding-agent/src/compaction.rs`

### Task 6: #6 Chỉ mục transcript

**Files:** `interactive/state.rs`

**Interfaces:** `pop_last_matching_item<F>(&mut self, F) -> Option<TranscriptItem> where F: FnMut(&TranscriptItem) -> bool`

- [ ] **1. Test `pop_reindexes_elapsed`** — Tạo ba item, user ở 1, turn_start_idx Some(2), elapsed 1→7 và 2→9. Xóa user rồi lấy khóa elapsed.

```rust
assert_eq!(state.turn_start_idx, Some(1));
assert_eq!(elapsed.get(&1), Some(&9));
assert_eq!(elapsed.len(), 1);
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib pop_reindexes_elapsed`
- [ ] **3. Sửa** — Sau pop thành công bỏ key bằng removed_idx, giảm key lớn hơn một đơn vị khi rebuild map. Chỉ giảm turn_start_idx nếu lớn hơn removed_idx. Giữ truncate cache hiện tại.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib pop_reindexes_elapsed` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix pop_reindexes_elapsed" -- crates/mehh-coding-agent/src/interactive/state.rs`

### Task 7: #7 Model cuối của subagent

**Files:** `subagent/runner.rs`, `subagent/tests.rs`

**Interfaces:** Giữ `build_prepare_next_turn_hook` hiện tại. Dùng `AgentLoopConfig::prepare_request: Option<mehh_agent::PrepareRequestHook>` để theo dõi model đã áp dụng. Trong `crates/mehh-agent/src/agent_loop.rs:198–235` cap được xét trước prepare_next_turn nhưng cancellation được xét lại sau hook và có thể bỏ qua update. Ở dòng 284 request mới nhận current_model.

- [ ] **1. Test `manifest_tracks_worker_switch`** — Mở rộng fixture subagent_lead_worker_switch_recomputes_reasoning_and_respects_cache_env với hai lượt faux lead → worker, dừng trước khi đổi lại. Chạy riêng trường hợp worker provider khác `faux`, active_key None, resolver giả trả Err ngay lần đổi đầu (không dùng Ok(None)). Thêm ca max_turns=1. Đọc manifest sau finalize.

```rust
assert_eq!(ok.model_id, worker.id);
assert_eq!(failed.model_id, lead.id);
assert_eq!(capped.model_id, lead.id);
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib manifest_tracks_worker_switch`
- [ ] **3. Sửa** — Tạo Arc<Mutex<String>> từ base_config.model.id mỗi attempt. Bọc prepare_request, gọi hook cũ nếu có, trả nguyên update. Khi chưa hủy ghi ID từ update.model nếu có, nếu không lấy request.model.id. Không giữ mutex qua await. Trong select lưu kết quả rồi chép ID vào manifest trước mọi return kể cả sau grace khi timeout/cancel. Không ghi đè lần đổi tiếp theo trong apply_lead_worker_target.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib manifest_tracks_worker_switch` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix manifest_tracks_worker_switch" -- crates/mehh-coding-agent/src/subagent/runner.rs crates/mehh-coding-agent/src/subagent/tests.rs`

### Task 8: #4 Thu hồi Go cache

**Files:** `post_edit_check.rs`

**Interfaces:** `check_level1_batch(&[PathBuf], bool, &Path, AutoVerifyRuntime, PermissionMode, &SandboxConfig, bool, Option<&ToolInspectionManager>, &CancellationToken, Option<&Arc<mehh_sandbox::ProxyPool>>) -> Vec<String> (async)`

- [ ] **1. Test `dropped_go_check_cleans_cache`** — Tạo go.mod và main.go tạm trên Unix. Dưới ENV_MUTEX đặt go giả đầu PATH, ghi GOCACHE vào file báo sẵn sàng rồi ngủ tối đa 10 s. Khôi phục PATH qua guard. Chờ file tối đa 5 s, abort và await JoinHandle của batch. Kiểm tra thư mục sau tối đa 5 s.

```rust
assert!(path.file_name().unwrap().to_string_lossy().starts_with("mehh-gocache-"));
assert!(!path.exists());
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib dropped_go_check_cleans_cache`
- [ ] **3. Sửa** — Trong closure spawn_blocking gọi `create_dir_all(std::env::temp_dir())`, tiếp theo `create_dir(&temp_gocache)` độc quyền cho UUID, chỉ tạo và trả guard `struct GoCacheDir(PathBuf)` khi thành công. Nếu tạo thư mục hoặc join thất bại, `continue` vòng checked_go, giữ nguyên diagnostics và chạy các gói còn lại. Drop chuyển remove_dir_all sang blocking pool nếu có runtime, nếu không thì dọn đồng bộ. Đường bình thường chuyển guard sang spawn_blocking để dọn và chờ hoàn tất, tránh xóa hai lần bằng cách lấy path qua mem::take và bỏ qua path rỗng.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib dropped_go_check_cleans_cache` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix dropped_go_check_cleans_cache" -- crates/mehh-coding-agent/src/post_edit_check.rs`

### Task 9: #10 Hoàn tất walk

**Files:** `file_complete.rs`

**Interfaces:** `InFlightWalkGuard::take_callbacks(&mut self) -> Vec<InFlightCallback>`

- [ ] **1. Test `walk_unwind_runs_waiters`** — Trong catch_unwind tạo guard cho key riêng, đăng ký hai callback tăng biến đếm xen một callback panic, gây panic khi guard còn armed. Đọc bộ đếm và map sau unwind.

```rust
assert_eq!(calls.load(Ordering::SeqCst), 2);
assert!(!map.contains_key(&key));
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib walk_unwind_runs_waiters`
- [ ] **3. Sửa** — Dùng take_callbacks để rút danh sách một lần trong Drop khi armed. Để guard tự drop cả trên đường thành công, bỏ vòng gọi riêng. Thả khóa trước khi gọi. Bọc từng callback trong catch_unwind(AssertUnwindSafe(cb)) để tránh double panic.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib walk_unwind_runs_waiters` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix walk_unwind_runs_waiters" -- crates/mehh-coding-agent/src/file_complete.rs`

### Task 10: #10 Giới hạn cache alias

**Files:** `file_complete.rs`

**Interfaces:** `insert_raw_key(map: &mut HashMap<PathBuf, PathBuf>, key: PathBuf, canonical: PathBuf, evicted: Option<&Path>)` dùng chung ở `populate_walk_cache` và `complete_file_paths`.

- [ ] **1. Test `walk_alias_cache_bounded`** — Tách nguyên logic chèn hiện tại thành insert_raw_key với signature dưới đây, dùng map cục bộ cho 66 key khác nhau, evicted None. Ghi nhận độ dài tối đa và số còn lại.

```rust
assert!(peak <= 64);
assert_eq!(last, 64);
assert!(has_newest);
// Map đủ 64 key, target_alias là key duy nhất trỏ target_canon.
insert_raw_key(&mut map, updated.clone(), replacement.clone(), None);
assert_eq!(map.len(), 64);
assert_eq!(map.get(&updated), Some(&replacement));
insert_raw_key(&mut map, fresh.clone(), other, Some(&target_canon));
assert!(!map.contains_key(&target_alias));
assert!(map.contains_key(&fresh));
assert_eq!(map.len(), 64);
```

- [ ] **2. RED** — `cargo test -p mehh-coding-agent --lib walk_alias_cache_bounded`
- [ ] **3. Sửa** — Trong insert_raw_key chỉ evict khi `!map.contains_key(&key) && map.len() >= 64`. Ưu tiên một alias trỏ vào evicted, nếu không có chọn một key bất kỳ, sau đó insert. Trong populate_walk_cache giữ lại oldest_key vừa loại, thả khóa walk_cache rồi truyền evicted.as_deref(). Trong complete_file_paths nhánh cache hit thay insert trực tiếp bằng cùng helper với None. Không giữ hai khóa đồng thời. Kiểm tra cả hai caller bằng `rg -n 'raw_key_cache|insert_raw_key' crates/mehh-coding-agent/src/file_complete.rs`.
- [ ] **4. GREEN** — `cargo test -p mehh-coding-agent --lib walk_alias_cache_bounded` phải PASS.
- [ ] **5. Commit** — `git commit -m "fix walk_alias_cache_bounded" -- crates/mehh-coding-agent/src/file_complete.rs`

## Kiểm tra cuối

- [ ] `cargo test -p mehh-coding-agent --lib` qua toàn bộ, gồm prune atomicity và repetition.
- [ ] `cargo clippy --no-deps -p mehh-coding-agent --all-targets -- -D warnings` thoát 0.
- [ ] `cargo test -p mehh-cli --test workspace_guardrails --test anti_drift_guardrails` qua cả hai suite. Khi mehh.exe bị khóa dùng target tạm riêng theo AGENTS.md.
