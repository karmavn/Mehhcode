# Dọn 11 file Rust: giảm code thừa, giữ hợp đồng của Mehhcode

Ngày: 2026-12-25. Trạng thái: đề xuất B, chờ duyệt thiết kế. Chưa cho phép sửa source.

## Mục tiêu và giới hạn

Giảm số đường xử lý cùng một việc, bỏ phần nội bộ không thể chạy trong bản nhúng và tách các trách nhiệm khó kiểm tra. Giữ kết quả quan sát được, ngoại trừ các sửa lỗi có test và chính sách ngân sách undo dưới đây. Tách biệt sửa hành vi, xóa code, di chuyển và tối ưu. Không lấy số dòng mỗi file làm KPI.

Mốc khảo sát: `8d2e32cd4a15759420227185fcf4d100ee0ad9b2` cộng các thay đổi chưa commit của phiên khác. 34.972 dòng vật lý; 12.939 dòng từ module test cuối đến EOF, không phải số dòng xóa được. 22.033 dòng còn lại gồm cả comment, dòng trắng và helper test. Kết quả 2.036 pass, 1 fail, 2 ignored chỉ mô tả lần audit, không phải baseline sạch.

Không thêm dependency, không sửa manifest, không đổi API public, key TOML/YAML, schema tool, wire format, thứ tự ưu tiên quyền hoặc phạm vi network. Không port RustXNG trong đợt này. Không thay đổi tệp bẩn của phiên khác. Không xóa test chỉ để test xanh. Không thêm wrapper một nơi dùng chỉ để giảm LOC, `allow(dead_code)` hay ngoại lệ guardrail.

## Phương án

- A — Chỉ gộp đoạn trùng chắc chắn. Ít xung đột nhưng giữ luồng index không chạy và event loop quá lớn.
- B — Dọn nội bộ theo bằng chứng, giữ bề mặt tương thích, tách theo trách nhiệm. Chọn hướng này cho bản thiết kế vì giảm code thực mà không bắt caller đổi API. Chi phí là phải giữ stub và kiểm tra cả caller ngoài 11 file.
- C — Bỏ luôn API/config không thấy caller. Giảm thêm code nhưng có thể phá consumer ngoài repo và xung đột đề xuất port v1.4.1. Không chọn.

## Phạm vi và quyền xóa

Đường dẫn dưới `crates/`. Giữ file gốc là điểm vào module; chỉ tạo module con khi có trách nhiệm riêng. Mọi đợt phải kiểm tra cả định nghĩa, re-export, caller, cfg, fixture, test và guardrail đọc source. Tên hàm quan trọng hơn số dòng sau di chuyển. Theo `AGENTS.md`, chỉ xóa phần do chính đợt sửa làm lỗi thời. Mục có sẵn ngoài quyền sở hữu chỉ được đánh dấu đề xuất, không tự xóa.

| File gốc | Được thay đổi sau khi có bằng chứng | Phải giữ |
|---|---|---|
| `mehh-search/src/aggregator.rs` | Loại scheduler/merge chỉ nhận index không bao giờ mở; tách chọn engine, chạy và hợp nhất kết quả | `Searcher`, `IndexHandle`, hai field public, reload/query API, deadline, thứ tự, mode, fallback, explain, engine offline |
| `mehh-search/src/settings.rs` | Dùng chung logic đọc `extra` với `engine/mod.rs`; tách validation nếu cần | Cả hai bộ method public, giá trị mặc định, profile, merge, validation và cảnh báo compatibility |
| `mehh-search/src/results/mod.rs` | Bỏ `_query_terms` của hàm private, gộp hấp thụ metadata; bỏ tính lại title nếu invariant được test | Hai điều kiện dedup riêng biệt; winner, tie, nguồn, thứ tự và cặp engine/position |
| `mehh-search/src/fetch/direct.rs` | Tách các bước fetch; chỉ thu hẹp nhánh redirect test sau khi có test tương đương qua reader thật | `PageSource`, `with_source`, `from_settings`, manual redirect, policy từng hop, DNS, robots, timeout, cache, body cap |
| `mehh-tools/src/undo_edit.rs` | Ngân sách, revision, gộp restore/deletion theo pha; tách store, prepare, rollback và diff | Kiểm tra path, drift, thứ tự lock, cancellation, permission, move, rollback và history |
| `mehh-tui/src/components/editor.rs` | Chia sẻ quyết định ngắt dòng với `ansi.rs` khi có parity; tách điều hướng và chỉnh sửa | Tọa độ ký tự/byte/cột, grapheme, marker paste, history và autocomplete |
| `mehh-coding-agent/src/interactive/events/mod.rs` | Gộp chuẩn bị input; tách dispatch khỏi vòng chờ; tận dụng `input.rs`, `signals.rs`, `tasks.rs` | Thứ tự sự kiện, render approval trước input, deferred event, MCP reconnect và terminal cleanup |
| `mehh-coding-agent/src/interactive/render.rs` | Tách Markdown streaming/cache, transcript, modal/dock và bố cục | Frame, vùng click, scroll anchor, theme invalidation, cursor và trạng thái streaming |
| `mehh-mcp/src/client.rs` | Gộp tạo timeout outcome; tách reader, request và cleanup theo lifecycle | Khác biệt trước/sau send, initialize, max total, EOF, close, Drop và pending guards |
| `mehh-mcp/src/tool_adapter.rs` | Dùng chung lookup, request/projection, MIME/decode nếu cùng semantics | Tên/schema, quyền, single/multi-server pagination, lỗi từng server, giới hạn text/image/disk riêng |
| `mehh-coding-agent/src/permissions.rs` | Tách store, normalization và evaluation; chỉ tái dùng `PrefixEval` cùng rule và dialect | Workspace/global/session precedence, wildcard, AskBefore, fail-closed, multi-target, URL/path/shell |

31 API không thấy caller production trong lần quét cũ **không phải danh sách xóa**. Giữ nguyên cả wrapper, kể cả khi chỉ thấy test gọi. Không mặc định gộp hai `PageReader` hoặc xóa embedding, official lookup, provider, parser hay nhánh deny. Không coi tính năng tắt trong `web/backend.rs::hardened_settings` là code chết của thư viện.

## Các quyết định hành vi cần duyệt

### Session: đổi model không đồng nghĩa dựng lại tool

Tại `mehh-coding-agent/src/agent_session/{mod,tools,tests}.rs` và `subagent/runner.rs`, phân biệt cập nhật dữ liệu sống với thay đổi cấu trúc. Khi chỉ đổi model/handler, cùng `Arc` phải quan sát handler, model, provider và khóa hiện hành ở lần chạy mới. Kiểm tra worker riêng, đổi provider và xóa cache khóa; không bỏ refresh nếu nó còn phục vụ cấu hình chỉ được chụp lúc dựng tool. Khi rebuild hoặc đổi catalog, cho phép `Arc` mới, đồng bộ mọi slot hiện diện trong `eager_builtin_source`, `deferred_builtin_tools`, `tools`, `deferred_catalog` sau khi gán danh sách mới; không đưa tool bị lọc trở lại. Không sửa assertion để hợp thức hóa lỗi.

Đây là hạng mục riêng ngoài 11 file. Các file đang bẩn: chỉ chẩn đoán trên bản hiện tại. Tái hiện ở baseline sạch được phép dùng; nếu chỉ lỗi ở bản bẩn, trả lại phiên sở hữu và không ghi nhận đã sửa. Không trộn bản bẩn vào commit dọn code.

### Undo: giới hạn dữ liệu khôi phục trước lần ghi đầu tiên

Đề xuất thêm ngân sách **16 MiB dữ liệu snapshot đĩa giữ lại cho mỗi transaction undo**, độc lập ngân sách lịch sử 16 MiB. Đây không phải cam kết giới hạn RSS. `MAX_SNAPSHOT_BYTES` 4 MiB, giới hạn mỗi lần đọc drift 16 MiB và `MAX_DIFF_INPUT_BYTES` 4 MiB có ý nghĩa khác nhau; không thay thế lẫn nhau.

Trong `prepare_transaction_undo`, tính tổng bằng phép cộng có kiểm tra tràn cho tất cả `Present`, bao gồm cả hai đầu move. Tính theo bytes thực đọc, không chỉ metadata. Chấp nhận đúng giới hạn. Vượt tổng: trả lỗi rõ trước phase 2, không tạo thư mục, ghi, xóa hay tiêu thụ transaction, kể cả `force=true`. Không đánh dấu file là `PresentOversized` chỉ vì hết ngân sách chung. Giữ ngữ nghĩa file vượt ngưỡng riêng: không force thì từ chối theo kiểm tra drift hiện hành; force vẫn giữ cảnh báo không thể khôi phục và thứ tự xóa cuối. Không hứa rollback tuyệt đối khi thao tác đã thuộc diện unrestorable.

Đọc tuần tự từng file bằng `read_file_bounded`, kiểm tra và trừ ngân sách ngay sau mỗi lần đọc, trước khi giữ buffer để đọc đầu move tiếp theo. Ngoài phần đã giữ, cho phép tối đa một buffer đọc tạm với byte thăm dò. Kiểm thử cap+1 bằng hai file đều dưới ngưỡng từng file, không dùng một file oversized làm bằng chứng cho giới hạn tổng. Không nhân bản payload vào rollback log. Đề xuất chia sẻ buffer bất biến qua `Arc<Vec<u8>>` giữa `DiskSnapshot`, `RollbackStep` và diff, tránh copy lại dữ liệu khi chuyển từ `Vec`. `RollbackStep` dùng chung tại `mehh-tools/src/core/fs.rs` và `apply_patch/tool.rs`: kiểm tra mọi constructor, consumer và test trong cùng thay đổi. Không đổi API public. Nếu cần sửa file dùng chung đang bẩn, dừng hạng mục đó. Đo riêng dung lượng logic, cấp phát tạm và chi phí diff; không gộp các con số này.

Giữ thứ tự: restore bình thường → đổi tên chỉ khác hoa thường → xóa có thể rollback → xóa oversized. Không xóa key vừa restore. Kiểm tra cancel trước ghi; sau khi bắt đầu ghi không tự thêm điểm thoát bỏ qua rollback. Trả cả lỗi gốc và lỗi rollback nếu có.

### Undo: thu hồi revision không tái sử dụng quyền cũ

Giữ revision riêng cho key còn history. Khi key mất history cuối, bỏ entry và nâng `clear_revision_floor` lên revision toàn cục mới. Key không có history trả floor; không trả lại giá trị cũ sau chuỗi absent → push → pop → absent. `clear` tiếp tục nâng floor. Áp dụng cả eviction theo ngân sách, detach move, pop, invalidate và xóa transaction. Kiểm tra tại cuối mutation dưới mutex: số revision riêng không lớn hơn số key còn history. Không lọc theo TTL.

Đánh đổi: thay đổi ở key khác có thể làm approval của một key **không có history** hết hiệu lực sớm, phải kiểm tra lại; không được làm approval cũ hợp lệ trở lại. Key còn history không đổi revision chỉ vì key khác bị thu hồi. Giữ cách so sánh revision sau approval trong `tool_inspection.rs` và `undo_edit.rs`. Test giả lập approval cũ, không chỉ so kích thước map.

### Search: giữ stub, bỏ xử lý đầu vào bất khả thi

Đối chiếu đề xuất `2026-12-24-mehhsearch-v141-targeted-port-design.md` nếu có; tài liệu đó chưa được duyệt và không phải phụ thuộc build. `open_index_at` hiện luôn `Ok(None)`. Trước khi xóa, xác minh không có đường nạp index khác qua constructor, reload, feature hoặc API. Chỉ khi đúng mới bỏ phần riêng của `bounded_index_search`, `collect_index_answers`, `merge_index_hits`, `local_answers_suffice`, `blend_index_hits` và type/helper mất hết caller. Không xóa helper có chức năng ngoài luồng đó. Nếu port khác đã đổi điều kiện, dừng và đánh giá lại.

Giữ `localindex.rs`, `local_index`, `wiki_index`, `has_open_index`, `reload_local_indexes`, `is_local_only`, cấu hình và nhận dạng nguồn trong `query.rs`/`results/mod.rs`. So khớp `search_mode`, `fallback_used`, lỗi engine, thứ tự và số lần gọi fake engine ở Hybrid, LocalFirst, ExternalOnly, LocalOnly, strict và bang chọn nguồn. Khi không có index, LocalOnly không tự gọi mạng hay đổi sang external; khóa kết quả hiện hành, kể cả lỗi không có nguồn. `research/executor.rs` không fetch hoặc gọi LLM ở chế độ local-only. Không đồng nhất engine `is_offline()` với local index. Không đưa `doc_catalog` vào phạm vi này.

Với dedup, chỉ tính 4-gram khi thực sự có cặp cùng bucket. Không để snippet ngắn tham gia merge, giữ cache đúng sau swap, giữ title khác số phiên bản và metadata của bên thắng. Khi chuyển sang lazy, `None` có thể trở thành trạng thái hợp lệ; không xóa nhánh dựng grams dựa trên invariant cũ. Nếu bỏ thuật toán index private, thay test chỉ của thuật toán đó bằng test hành vi stub/không gọi mạng trước; ghi rõ ánh xạ, không giữ bản sao thuật toán trong test.

### TUI, MCP, quyền: ranh giới kiểm thử

- Mouse, Paste, Key: drain tín hiệu → restore draft → xử lý autocomplete → nếu approval mới chưa render, render và bỏ input đó. Không biến render bắt buộc thành render cuối frame. Giữ thứ tự batching scroll, pending reconnect và turn persistence. Chỉ sửa khác biệt `warmed_ac` hoặc cursor history sau khi có test tái hiện.
- Editor: cùng quyết định wrap cho render và di chuyển dọc, tách ánh xạ ANSI sang cột hiển thị khỏi chỉ số ký tự đầu vào. So sánh prefix, tab, space dài, độ rộng 0/1, NFD tiếng Việt, emoji ZWJ, CJK và marker. Không đổi thuật toán nếu không chứng minh parity. Kiểm tra frame/cache khi resize, đổi theme, streaming bị sửa giữa chuỗi và scroll.
- MCP: test cancel lúc gửi và sau gửi, total deadline dù có progress, initialize không gửi cancel sai, handler trùng ID, EOF, close lặp, Drop khi không có runtime. Không ép `Drop` đi qua cleanup async. Giữ cap và schema riêng giữa tool output, resource và disk. Kiểm tra single server, fan-out, cursor, lỗi từng server và cancel.
- Quyền: bảng test chéo workspace/global/session với wildcard, prefix, dialect, chained/unparseable, path không resolve, URL, nhiều target và file cấu hình hỏng. Không xóa guard dựa trên suy đoán unreachable. Kết quả gồm verdict, lý do và preview. Không đổi `mehh-execpolicy` để làm test qua.

## Thứ tự, phụ thuộc và cổng nghiệm thu

Mỗi dòng là một mốc kiểm tra thiết kế; không phải lệnh cho phép thi công. Mặc định theo thứ tự 0–7. Mỗi sửa hành vi có test đỏ trước, xanh sau. Refactor thuần phải có test đặc trưng xanh trước và sau. Mọi thay đổi đường dẫn cập nhật guardrail ngay trong cùng commit, không chờ mốc 6.

| Wave | Phạm vi và phụ thuộc | Điều kiện kết thúc |
|---|---|---|
| 0 | Chụp SHA, status, baseline sạch và kết quả bản đang sửa riêng; kiểm tra API, caller, test và số đo | Có danh sách file thuộc phiên khác, lỗi tái hiện, fixtures và lệnh chạy lại. Không dùng baseline bẩn để xác nhận bản sạch. |
| 1 | Sau 0: ba hạng mục độc lập: session, ngân sách undo, revision. Sửa TUI xác nhận được trong commit riêng | Hai test session dưới đây đúng contract; undo tại cap, cap+1, nhiều file, move, force, rollback lỗi giữa chừng, eviction >1.024 key và approval cũ đạt yêu cầu. Hạng mục do phiên khác giữ phải ghi blocked; không nhận đã hoàn thành. |
| 2 | Sau 0 và kiểm tra xung đột port: thu gọn index và tham số private | Không còn tạo hàng đợi hay chờ kết quả index luôn rỗng; test mode, bang, offline, reload, config, redirect và consumer `mehh-tools` qua. |
| 3 | Sau 2: gộp accessor/dedup; sau 1: gộp restore/deletion; MCP gộp timeout và projection độc lập | So đầu ra fixture trước/sau; không dựng grams cho bucket đơn; không đổi thứ tự rollback hoặc hành vi cancel. |
| 4 | Sau test TUI ở 0/1: input, editor, render tách riêng | Approval liên tiếp, hotkey, cursor, frame, scroll, autocomplete và terminal teardown qua. |
| 5 | Sau 1/3: tách lifecycle MCP, phase undo, store/evaluator permissions; mỗi subsystem một thay đổi riêng | Test tích hợp, public paths và guardrail tương ứng qua; không đổi verdict hay dữ liệu đĩa. |
| 6 | Sau phần tương ứng 2–5: chuyển test inline lớn sang module con; tách theo trách nhiệm còn lại | So danh sách test theo tên/hành vi, kể cả test bị ignore. Giữ `cfg(test)`, visibility và test discovery. Không tính di chuyển là xóa. |
| 7 | Sau tất cả phần đã duyệt: chạy lại ma trận, review diff và số đo | Không có lỗi chưa giải thích, không có hạng mục bắt buộc bị chặn, không hạ guardrail. Công bố phần giữ lại và lý do. |

Có thể tiếp tục hạng mục độc lập khi một hạng mục bị chặn; không tiếp tục hạng mục phụ thuộc. Không chỉnh file bên ngoài scope để làm baseline xanh. Nếu cần rollback thay đổi, chỉ đảo commit riêng của đợt với sự đồng ý của chủ repo; không reset/stash checkout chung.

## Kiểm chứng

Chạy từng lệnh trong repo, mỗi lần 1–2 crate, timeout 180 giây. Không `--workspace`, `--release` hay target dir dùng chung giữa phiên. Mỗi crate chạm tới chạy `cargo check -p <crate>`, `cargo clippy --no-deps -p <crate>` và `cargo test -p <crate> --lib`. Với CLI kiểm tra thêm `cargo check -p mehh-cli --bin mehh`, `cargo clippy --no-deps -p mehh-cli --bin mehh` và `cargo test -p mehh-cli --bin mehh`. Kiểm tra lại các tên target trước khi chạy nếu baseline đã đổi.

```text
cargo test -p mehh-coding-agent --lib set_approval_handler_and_set_model_take_effect_in_existing_subagent_without_rebuilding
cargo test -p mehh-coding-agent --lib rebuild_tool_exposure_keeps_refreshed_subagent_tool
cargo test -p mehh-tools --test test_undo_edit --test test_regressions
cargo test -p mehh-search --test redirect_policy
cargo test -p mehh-coding-agent --test test_approval_gate --test test_interactive_approvals --test test_tool_inspection
cargo test -p mehh-mcp --test test_annotations
cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts
```

Test thứ hai của session có trong thay đổi chưa commit lúc khảo sát. Nếu baseline sạch chưa có, ghi thiếu và phối hợp với phiên sở hữu; chạy 0 test không tính pass. Với test môi trường dùng `ENV_MUTEX`/`ENV_LOCK` và khôi phục biến. Không phụ thuộc mạng thật. Chạy guardrail CLI cùng cụm trên khi thay đổi đường dẫn và ở wave 7. `wiring_contracts.rs` phải đọc handler thực; `anti_drift_guardrails.rs` phải quét production module mới; `workspace_guardrails.rs` không tăng tổng budget HTTP builder. Kiểm tra âm bằng fixture thiếu handler hoặc thêm builder, không sửa checkout chung để thử.

Với `mehh-search` chạy thêm `cargo check -p mehh-tools` để kiểm tra adapter, kể cả khi không sửa adapter. Thực hiện test rollback theo platform: case-only và readonly trên Windows; permission và symlink trên Unix. Ghi rõ platform chưa chạy, không tính test bị loại bởi cfg là đã kiểm chứng.

Đo trước/sau cùng máy, toolchain, profile, input và số luồng. Dùng fixture cố định, 3 lần làm nóng và 20 lần đo, báo median/p95. TUI: transcript 1.000 và 10.000 item, cache nóng/lạnh; editor: dòng 10.000 ký tự hỗn hợp. Search: 100 snippet đủ dài, bucket duy nhất so với trùng, đếm lần dựng grams. Undo: nhiều file nhỏ, đúng ngưỡng và vượt 1 byte, ghi high-water bytes giữ lại và số entry revision sau eviction. Không dùng RSS thay cho kiểm tra ngân sách logic. Nếu median hoặc p95 chậm hơn 10%, lặp lại và điều tra trước khi nhận tối ưu. Không kết luận nhanh hơn khi thiếu phép đo.

Báo cáo diff theo subsystem, gồm cả file con mới. Tách commit di chuyển khỏi commit xóa để so LOC thật. Ghi dòng production/test, hàm dài nhất, nhánh trùng đã hợp nhất, API giữ lại, test mới/thay thế và kết quả từng lệnh. Không tuyên bố coverage tương đương chỉ dựa vào số test.

## Phần người triển khai tự quyết

Tên private helper, cách chia module con, fixture và công cụ đo có sẵn do người triển khai chọn. Không tự quyết thay đổi public API, tăng ngân sách, bỏ kiểm tra bảo mật hoặc chấp nhận regression. Nếu yêu cầu khác thiết kế, dừng phần đó và xin duyệt lại.
