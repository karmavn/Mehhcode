# MehhCat · TUI Rust

Mục tiêu là nhìn thấy đúng mẫu mèo pixel đã chọn khi mở Mehhcode và vẫn đọc được code, quyền chạy và trạng thái model trong phiên dài.

## Phạm vi

Dùng `mehh-tui` và `mehh-interactive` trên nhánh `codex/mehhcode-harness`. Giữ điều khiển chuột, phím tắt, editor nhiều dòng, diff, Markdown, bảng tác vụ, hộp xin quyền và các lệnh hiện có. Không thay đổi đường print, JSON, sandbox hay dependency.

## Task 1 · Màn hình chào

- [x] Kiểm tra logo 13×6, màu lavender #B4A1FF và mint #78E6C3, theme sáng và không màu.
- [x] Dựng logo cạnh phiên bản, model, workflow, quyền và thư mục thật. Các lệnh kết nối, chọn model, mở phiên, cài đặt và trợ giúp dùng vùng bấm của renderer.
- [x] Thu gọn theo chiều rộng và chiều cao. Giữ chỗ cho editor, không che cảnh báo hoặc hộp thoại.

## Task 2 · Phiên làm việc

- [x] Đổi biểu cảm khi chờ, suy nghĩ, chạy tool, kết thúc hoặc lỗi. Chớp mắt, vểnh tai rồi nghỉ khi để yên. Chỉ vẽ lại lúc đổi biểu cảm.
- [x] Giữ thanh chat gọn, làm rõ chỗ nhập và gợi ý thao tác, bảo toàn vùng click và nội dung bản nháp.

## Task 3 · Nghiệm thu

- [x] Test Rust từng phần trước và sau thay đổi, chạy test thư viện TUI, CLI guardrails, check, clippy và build debug.
- [x] Xuất các khung ANSI từ renderer Rust bằng fixture offline, xem bản tối, sáng, hẹp và phiên đang làm việc. Đo độ trễ khi stream.

## Review Focus

Kiểm tra vùng click sau cắt chữ Unicode, diện tích cho prompt và modal, trạng thái khi chưa kết nối, màu khi NO_COLOR, nhịp vẽ khi idle và tính trung thực của thông tin quyền.

## Nhật ký

Mốc `871f04d` có thay đổi cục bộ từ các đợt trước. Giữ chung working tree để sử dụng đúng mã hiện tại. Dùng fastsh và ghi kết quả tại đây vì môi trường Windows không có Bash. Task 1 và 2 dùng chung theme và header. Task 3 kiểm tra cả hai bằng render_interactive_frame.

- Task 1 đã qua test sau khi tái hiện thiếu logo và màu cũ. Từ 52×17 có logo đầy đủ, từ 80 cột có thêm danh sách lệnh bên phải. Khi mở hộp kết nối lần đầu, cần 23 dòng để dành chỗ cho lựa chọn.
- Task 2 đã qua các test biểu cảm, thu gọn, giữ bản nháp và kết thúc hẹn giờ. Các trạng thái chờ kéo dài tổng cộng 21,16 giây rồi dừng. Không bật thêm vòng lặp 80 ms cho hoạt ảnh.
- Khi mở Settings, vị trí cũ của nút Settings trên màn hình chào có thể nằm trong hộp thoại. Test chuột giờ xác minh trực tiếp vùng trợ giúp ở dòng cuối đã trở thành vùng đóng hộp thoại, đồng thời giữ kiểm tra chặn click khi xin quyền.
- Sau rà soát, bỏ dấu xanh cạnh model vì số lượng provider đã kết nối không xác nhận được provider đang chọn. Kiểm tra cả nhóm tool mới nhất để giữ biểu cảm khi các tool kết thúc khác thứ tự. Cả hai test hồi quy đã thất bại trước sửa và qua sau sửa.
- `cargo test -p mehh-interactive -p mehh-tui --lib --no-fail-fast` qua 254 + 211 test, 5 test thủ công không chạy mặc định. Dùng `cargo test -p mehh-interactive --lib mehhcat_preview -- --ignored --nocapture` để xuất các khung hình dùng dữ liệu mẫu.
- Task 3 đã chạy riêng `mehhcat_preview` và `jobs_input_under_stream`. P95 nhập liệu 23,15 ms ở 100 cập nhật mỗi giây. Đã xem bản dựng ANSI với model và tác vụ giả lập, chưa thử bằng tài khoản thật.
- CLI qua 24 anti-drift, 29 workspace và 8 wiring contracts. Cargo check và Clippy của hai crate giao diện đều qua. Build debug trên Windows trả về `mehh 0.1.0`.
