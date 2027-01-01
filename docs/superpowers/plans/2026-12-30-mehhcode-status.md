# Mehhcode · Tiến độ kiểm chứng harness

Theo [lộ trình](../specs/2026-12-30-mehhcode-harness-roadmap.md) trên Windows (số đo harness ghi nhận ngày 2026-12-30; số đo giao diện MehhCat xem [2026-12-31-mehhcat-tui.md](2026-12-31-mehhcat-tui.md), ngày 2026-12-31). Các dòng dưới đây ghi nhận phần đã triển khai và phạm vi test. Checklist gốc còn bao gồm nghiệm thu trên máy khác, thử với dịch vụ thật và các bước phát hành.

| Mục | Phần đã triển khai | Đã kiểm tra |
|---|---|---|
| A0 | Thu gọn hướng dẫn, sửa nhận diện literal MCP trong mã production | Ba bộ guardrail CLI |
| A1 | Chọn workflow lúc khởi tạo, giữ mặc định khi bỏ cờ | Parser và bootstrap |
| A2 | Truy vấn bản đồ repo trong `analyze` theo profile | Schema và thực thi repo map |
| A3 | Giữ bằng chứng khi nén và bàn giao | Handoff và overflow |
| A4 | Tách L1 và test trực tiếp trong `/session` | Sửa sau test, thất bại, chạy nền và ngắt lệnh |
| B1 | `/jobs`, Alt+J, điều khiển agent con, lọc sự kiện cũ | Nhập khi bận và đo độ trễ |
| B2 | `/queue cancel ID`, từ chối kèm hướng dẫn | Hủy theo ID và kiểm tra không cấp quyền |
| B3 | Dừng riêng shell, giữ phần cuối output trong 16 KiB | PowerShell thật và cây tiến trình Windows |
| C1 | Giữ phase khi phát lại OpenAI Responses | Round trip JSONL và kiểm tra nguồn model |
| C2 | Nhận diện GLM, xử lý tool call | Fixture endpoint và FauxProvider |
| C3 | Chi phí phiên, tách lượt thiếu giá và thiếu usage | Ledger và reset khi đổi phiên |
| A5 | `/undo --preview` kiểm tra thay đổi ngoài dự kiến | Undo store và lệnh TUI |
| C4 | Preset global, giới hạn tool và cặp provider | Bootstrap, hiển thị, reload đồng bộ và bất đồng bộ không mở rộng quyền |
| C5 | Điều kiện review của adaptive, deep và survey | Ma trận định tuyến, giới hạn lượt |
| C6 | Reviewer không có tool, giới hạn dữ liệu, token và thời gian | Vòng lặp hai model giả lập với prompt dạng khối, lọc diff |
| C7 | So sánh theo cặp tách khỏi Baseline A; đồng bộ danh sách 9 `skip_reason` không null trong `tools/bench/harbor_agent.py` | 62 test Python (`python -B -m unittest discover -s tools/bench`, 2026-12-31), gồm dữ liệu mô phỏng, kiểm tra lệch `skip_reason` với Rust, tách suite Harbor và phát hiện sửa kết quả |
| B4 | Xác nhận chạy nền, giới hạn hai lệnh, thu hồi theo phiên | Trạng thái job và từ chối khi thiếu cô lập. Chưa nghiệm thu Unix |

## Các điều kiện còn mở

- Windows dùng sandbox Partial nên shell tiếp tục chạy ở foreground. Cần kiểm tra thu hồi cả cây con giữ pipe trên Unix Active, thời gian dừng thật và thao tác trực tiếp ở hai terminal.
- Chưa đo chất lượng hoặc chi phí trên API thật. Dry run benchmark vẫn bị chặn ở cả hai tier. Giữ nguyên manifest và Baseline A. Xem [hướng dẫn benchmark](../../../tools/bench/README.md).

## Đo TUI trên Windows

Bản test debug, khung 100×30 với 10.000 mục, mỗi lượt 20 mẫu. Đối chứng là cùng bản harness ngay trước khi tối ưu lấy dòng và bỏ qua tính toán cho mục tĩnh. Các cột là mili giây.

| Phiên bản | Lượt | Hot median | Hot p95 | Cold median | Cold p95 |
|---|---|---:|---:|---:|---:|
| Trước | 1 | 2,653 | 3,562 | 217,61 | 412,95 |
| Trước | 2 | 2,281 | 2,454 | 207,44 | 359,93 |
| Trước | 3 | 2,301 | 2,350 | 263,77 | 356,84 |
| Sau | 1 | 1,345 | 1,375 | 203,62 | 354,79 |
| Sau | 2 | 1,367 | 1,486 | 208,20 | 348,69 |
| Sau | 3 | 2,597 | 2,668 | 223,57 | 350,98 |

Trung vị của ba median hot giảm từ 2,30 xuống 1,37 ms, đạt mục tiêu 2 ms. Lượt thứ ba vẫn vượt 2 ms. Cold giảm từ 217,61 xuống 208,20 ms. Test `jobs_input_under_stream` đo p95 nhập 15,85 ms với 100 cập nhật mỗi giây trong 10 giây, 30 lần gõ. Đây là số đo trong bộ test, chưa tính thời gian terminal vật lý vẽ lên màn hình.
