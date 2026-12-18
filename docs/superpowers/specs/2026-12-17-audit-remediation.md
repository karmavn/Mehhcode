# Mehhcode — Phạm vi sửa lỗi từ ba nhóm kiểm chứng

Mốc đối chiếu là `6547a55` ngày 2026-12-17. Số A theo Task của Plan 001, B và C theo số finding riêng của từng đợt. Các kế hoạch ngày 15 và 16 tháng 12 có cùng cách đánh số Parts nhưng giải quyết tập lỗi khác. Chỉ dùng ba liên kết dưới đây cho đợt này.

## A — [Parts 1–3](../plans/2026-12-17-01-policy-sandbox-text.md)

1. Chỉ sinh quyền tự động khi toàn bộ phạm vi prefix an toàn. Giữ khả năng đề xuất `git status`, `git rev-parse HEAD` và kiểm tra tương thích với `ls -la`. Không thu gọn `git branch --show-current` thành `git branch`. Xét riêng rule đã lưu và quyền thủ công. POSIX phải giữ Deny khi có chuyển hướng hoặc dấu nháy kiểu shell, từ chối parse an toàn khi khoảng trắng Unicode làm thay đổi ranh giới token. Kiểm tra cả PermissionStore.
2. Bridge Linux phải trả đủ dữ liệu sau TCP half-close và thoát khi đầu proxy đóng trước.
3. Chặn ký tự điều khiển trong dòng HTTP trước khi chuyển tiếp, giữ HTAB. Chính sách metadata tối thiểu phải tương đương `mehh-ai/src/http_safety.rs` kể cả với IP riêng được phép. Các caller MCP và shell hiện mặc định tắt tùy chọn này.
4. Windows phải lọc môi trường kế thừa và môi trường caller tại backend. Giữ nguyên độ ưu tiên của proxy do sandbox cấp. MCP đã lọc một phần trước khi gọi.
5. Cho phép bốn URL tài liệu đã báo nhầm. Tiếp tục chặn token thật, thông tin đăng nhập và tham số nhạy cảm, kể cả sau giải mã URL. Nêu rõ cách xử lý fixture token ngắn.
6. TUI loại bỏ payload C1, xử lý ST và dấu đổi hướng. Giới hạn 1.024 Unicode scalar áp dụng khi lọc dữ liệu đầu vào. Trình đo chiều rộng, wrap và trích APC vẫn phải đọc được chuỗi đồ họa dài hợp lệ.

Ghi nhận giới hạn quét `.env` trên Linux. Giữ nguyên quyền ghi thư mục cha. Hai đường dẫn Cargo credentials đã có trong `prepare.rs`. Bash trên Windows dùng PowerShellCompat đúng với dialect hiện tại.

## B — [Parts 4–6](../plans/2026-12-17-02-mcp-agent-tools.md)

1. Bảo vệ cấu hình MCP global nhạy cảm khi merge trong workspace trusted. Project không được bật lại server được bảo vệ đã bị tắt ở global. Vẫn cho phép tắt và sửa mô tả. Chính sách thực thi lấy giới hạn chặt hơn của session và server.
2. Auto Mode phải yêu cầu duyệt khi classifier không thấy đầy đủ JSON. Ngưỡng hiện tại là 1.200 byte, dấu ba chấm không đủ để ra quyết định.
3. Giữ quyền hủy liên tục qua persist, compaction và retry ở cả hai nhánh overflow. Không chạy lại tool đã hoàn tất.
4. Sau overflow do provider xác nhận, cho phép thu gọn theo tổng byte văn bản thường từng ToolResult dù ước lượng cục bộ còn thấp. Loại phần checklist hợp lệ khỏi ngân sách. Giữ thứ tự ảnh xen văn bản và nội dung checklist. Retry lần nữa không tạo edit trùng.
5. Mỗi lần reload đọc Off tường minh trên đĩa, thu hồi quyền domain tạm của session và trạng thái tự nâng. Cấp lại một domain mới không khôi phục domain tạm cũ. Chỉ đặt cờ ngăn CLI tự nâng khi cấu hình trên đĩa chuyển sang Off tường minh. Reload không đổi cấu hình giữ hành vi CLI khởi động.
6. Mọi anchor ví dụ của EditTool phải qua parser hai ký tự.
7. Phản hồi handler MCP có thời hạn và báo lỗi, không giữ permit vô hạn khi writer bị nghẽn.
8. Dùng lại spill hợp lệ trên cache hit, tái tạo khi mất file, tránh chạy công việc CPU lớn trên Tokio worker.
9. Giữ đường đi qua workspace index khi các biến thể đường dẫn cùng trỏ tới một thư mục. Chỉ sửa sau khi test thể hiện lỗi. Không nới quyền đọc ngoài root.

## C — [Parts 7–10](../plans/2026-12-17-03-session-correctness.md)

1. Handoff dùng bộ đọc có giới hạn cho `.mehh/MOIM.md` với chính sách trust hiện hữu. Bỏ toàn bộ mục khi nội dung sau trim rỗng.
4. Thu hồi Go cache kể cả khi future bị drop. Việc hủy có trả outcome đã đi qua cleanup thông thường.
5. Thống kê prune theo ID duy nhất. Chỉ thay đổi khi giảm byte tại cả ba thời điểm xếp hàng, áp dụng trong bộ nhớ và lưu session. Bỏ qua kết quả đã prune.
6. Đồng bộ chỉ mục khi xóa phần tử giữa transcript.
7. Ghi đúng model đang hoạt động trong manifest khi chuyển Lead/Worker giữa các lượt.
8. Ước tính số token tiết kiệm theo ký tự, giữ số byte thật cho thống kê.
9. Bảo toàn loại từ chối của classifier. Kiểm tra riêng thư mục session là symlink hoặc junction trước khi áp dụng ngoại lệ đường dẫn.
10. Kết thúc trạng thái chờ khi walk unwind. Giới hạn cache ở cả đường populate lẫn cache hit, ưu tiên loại alias của thư mục vừa bị đẩy khỏi walk cache.

Loại C2 vì `set_permission_mode` đã cập nhật settings và xóa override. C3 dùng hai mutex nhưng cùng khóa hệ điều hành trên `auth.json.lock`, refresh sớm 60 giây có chủ đích. Chỉ mở lại khi có regression test chứng minh lỗi. C11–12 là tái cấu trúc riêng cần characterization test. Các đề xuất tính năng mới ngoài phạm vi.

## Thứ tự và nghiệm thu

- Ưu tiên A1 và B2. Trong B thực hiện B3 trước B4. Khi B và C cùng chạm `tool_inspection.rs`, hoàn tất B2 trước C9 và chạy lại test của cả hai. Không chạy chung target directory giữa các agent.
- Mỗi sửa đổi cần test đỏ do đúng nguyên nhân, bản sửa tối thiểu, test xanh và commit riêng chỉ gồm file liên quan. Nếu baseline đã xanh, xác minh test đi qua đúng nhánh rồi ghi nhận kết quả trước khi quyết định sửa. Dùng fastsh theo AGENTS.md, không sửa dependency, không chạy release hoặc toàn workspace.
- Với từng crate đã đổi, chạy `cargo test -p <crate> --lib`, các integration test liên quan và `cargo clippy --no-deps -p <crate> --all-targets -- -D warnings`. Chạy `cargo test -p mehh-cli --test workspace_guardrails --test anti_drift_guardrails`. Nếu binary bị khóa, dùng target tạm riêng và dọn sau khi chạy.
- Cần kết quả thật trên Linux cho UDS, Windows cho env và junction, Windows/macOS cho đường dẫn. Test bị lọc hết hoặc bị loại bởi cfg phải ghi là chưa chạy. Dùng fixture nội bộ và mock, không liên hệ dịch vụ metadata, provider thật hoặc đọc credential thật.
