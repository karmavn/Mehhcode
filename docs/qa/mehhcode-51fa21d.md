# Kiểm thử Mehhcode với GPT 6.1 Sol

> **Đã đóng QA-01 đến QA-04.** Nội dung bên dưới ghi lại hành vi của bản cũ. Các test hồi quy cho giao diện và xử lý tham số đã qua trên Linux.

| Mã | Test hồi quy |
| --- | --- |
| QA-01 | `qa01_subagent_batch_approval_preview_shows_all_tasks_on_wide_and_narrow_terminals` |
| QA-02 | `qa02_resumed_single_subagent_in_agents_panel_and_batch_no_duplicates` |
| QA-03 | `qa03_edit_args_validated_before_approval_prompt` |
| QA-04 | `qa04_undo_edit_reconciles_rail_turn_edits_and_files_tab` |

## Báo cáo gốc

**Bản kiểm thử** `51fa21d` (commit snapshot đã kiểm thử, không có trong lịch sử nhánh này) · **Môi trường** Linux Cloud · **Giao diện** terminal tương tác · **Quyền** Smart

Subagent đơn và nhóm hai subagent đều trả đúng kết quả. Vấn đề cần xử lý trước tiên là **người dùng phải quyết định duyệt cả nhóm khi chỉ nhìn thấy nội dung nhiệm vụ đầu tiên**. Ngoài ra, việc khôi phục phiên làm mất mục subagent đơn trong bảng Agents, và một yêu cầu sửa một dòng phải thử ba lần mới thành công.

## Tổng hợp

| Mã | Ưu tiên đề xuất | Phát hiện | Ảnh hưởng |
|---|---|---|---|
| QA-01 | Cao | Hộp duyệt nhóm chỉ hiển thị nhiệm vụ đầu | Thiếu thông tin để quyết định cấp quyền |
| QA-02 | Vừa | Agents báo danh sách trống sau khi tiếp tục phiên | Chat và bảng bên phải hiển thị thông tin mâu thuẫn |
| QA-03 | Vừa | Hai lần gọi edit thất bại sau khi duyệt | Người dùng phải duyệt lại một thay đổi đơn giản |
| QA-04 | Thấp | CHANGED vẫn có số dòng sau khi hoàn tác | Dễ nhầm lịch sử thao tác với thay đổi còn lại |

Đây là kết quả quan sát trên bản đã kiểm thử. Các tiêu chí bên dưới là đề xuất để kiểm tra bản sửa sau này.

## Điều kiện và dữ liệu thử

- Dùng binary debug `mehh`, model `fr/gpt-6.1-sol` qua provider `xingchi`, mức suy luận `medium`, tắt MCP. Dùng terminal giả lập bằng PTY, gửi phím và đọc màn hình, kích thước ban đầu 132 × 29.
- Máy Cloud cần proxy để ra Internet. Client của Mehhcode tắt proxy hệ thống nên kết nối trực tiếp báo `error sending request`. Lượt thử model thật dùng bộ chuyển tiếp cục bộ tới API tương thích OpenAI. Kết quả không xác nhận kết nối trực tiếp trên Windows.
- Dùng thư mục và cấu hình thử riêng. Lượt thử ngoại tuyến dùng provider `faux` để chủ động tạo lời gọi công cụ, còn đọc, ghi và chạy lệnh vẫn thực thi thật trên dữ liệu mẫu.
- Không dùng thời gian một lượt để suy ra tốc độ trung bình. Số đo gồm cả thời gian chờ mạng, model, công cụ và thao tác phê duyệt.
- Báo cáo chỉ trích nội dung cần thiết. Không cần công bố khóa API, dữ liệu xác thực hay toàn bộ nhật ký phiên để tái hiện.

### Dự án A — kiểm tra điều kiện tuổi

Tạo ba file trong một thư mục Git thử nghiệm. Lưu bản gốc vào Git trước khi thử để có thể đối chiếu sau khi hoàn tác.

**Quy định tuổi.md**

```text
Tuổi hợp lệ từ 18 trở lên. Mã QA: BANH-7492.
```

**check.py**

```python
def eligible(age):
    return age > 18
```

**test_check.py**

```python
import unittest
from check import eligible

class AgeTest(unittest.TestCase):
    def test_age(self):
        self.assertFalse(eligible(17))
        self.assertTrue(eligible(18))
        self.assertTrue(eligible(19))
```

Chạy `python3 -B -m unittest -q` trước khi sửa. Ca kiểm thử thất bại ở tuổi 18. Kết quả mong đợi cho 17, 18, 19 lần lượt là `False`, `True`, `True`.

### Dự án B — kiểm tra phân công

Dùng một thư mục riêng với hai file có nội dung độc lập.

| File | Nội dung |
|---|---|
| `a.txt` | Mã nhánh A là MUA-815. |
| `b.txt` | Mã nhánh B là NANG-621. |

### Khởi chạy

Cấu hình provider và model trong môi trường thử riêng. Từ thư mục mẫu, chạy lệnh sau với binary của bản cần kiểm tra.

```sh
mehh --provider xingchi --model fr/gpt-6.1-sol --thinking medium --permission-mode smart --no-mcp --trust --tools read,grep,ls,find,edit,write,undo_edit,subagent,bash
```

Chỉ dùng `--trust` cho thư mục thử do người kiểm tra tạo và kiểm soát. Giữ lưu phiên khi thử QA-02. Khi thử sửa và hoàn tác, dùng cùng một tiến trình. Lượt sửa thực tế có thêm `--no-session`.

## QA-01 — Thiếu nội dung khi duyệt nhóm

1. Trong dự án B, nhập yêu cầu sau.

   > Gọi subagent research đúng 1 lần với tasks gồm 2 việc độc lập: đọc a.txt tìm mã A, đọc b.txt tìm mã B. Không dùng prompt đơn, không tự đọc. Báo hai mã, nếu lỗi dừng sau một lần.

2. Quan sát hộp Smart trước khi chọn **Allow once**. Chỉ duyệt trên bộ dữ liệu thử.
3. Khi hoàn tất, nhấn `Alt+I`, `Enter`, `Esc`, `↓`, `Enter` để đối chiếu từng agent.

**Quan sát.** Hộp duyệt cho biết có hai việc nhưng chỉ hiện nội dung đọc `a.txt`. Cả hai nhánh thực sự chạy. Mỗi nhánh có ID riêng, đọc đúng file và trả đúng mã.

```text
2 tasks: Đọc tệp a.txt và báo chính xác mã A tìm được. Không chỉnh sửa tệp.

completed · read a.txt
completed · read b.txt
```

**Phạm vi.** Đây là thiếu thông tin trước khi phê duyệt. Lượt thử chưa cho thấy tác vụ có thể vượt qua quyết định từ chối. [Hàm tóm tắt](../../crates/mehh-coding-agent/src/audit.rs#L806) ghép số lượng với nhiệm vụ đầu tiên.

**Tiêu chí kiểm tra lại.** Người dùng đọc được từng nhiệm vụ trước khi duyệt, kể cả trên màn hình hẹp. Thử cả nhóm dài, hai nhiệm vụ có phạm vi khác nhau và thao tác từ chối toàn bộ nhóm.

## QA-02 — Tiếp tục phiên làm mất mục subagent đơn

1. Trong dự án A, yêu cầu đúng một subagent research đọc `Quy định tuổi.md` và `check.py`, báo mã QA và lỗi biên, không sửa file.
2. Duyệt, mở `Alt+I` rồi nhấn `Enter` trong lúc chạy. Đợi hoàn tất và thoát.
3. Mở lại bằng `mehh --continue` từ cùng thư mục, mở Agents và nhấn `Enter`.
4. Hỏi lại mã QA, yêu cầu không dùng công cụ.

**Quan sát.** Chat còn dòng `✓ subagent research completed`, nhưng Agents hiện `No subagents in this chat.` và Enter không mở được chi tiết. Model vẫn nhớ chính xác `BANH-7492`.

**Đối chiếu mã.** [Đường khôi phục](../../crates/mehh-interactive/src/commands/mod.rs#L290) lấy danh sách từ `children`. [Kết quả đơn](../../crates/mehh-coding-agent/src/subagent/mod.rs#L1531) lưu `child_id` trực tiếp. [README](../../README.md#L48) đã nêu giới hạn lưu lịch sử chi tiết trong phiên hiện tại. Vấn đề ở đây là thông báo phủ nhận cả sự tồn tại của agent.

**Tiêu chí kiểm tra lại.** Khi chỉ có `child_id`, hiện tối thiểu ID, chế độ và trạng thái đã lưu. Nếu thiếu nhật ký, thông báo rõ. Kiểm tra thêm nhóm có `children` để tránh hiển thị trùng.

## QA-03 — Edit nhận hai kiểu đối số cùng lúc

1. Trong dự án A ở trạng thái ban đầu, yêu cầu đọc hai file Python và chỉ sửa điều kiện trong `check.py`. Yêu cầu không chạy lệnh.
2. Kiểm tra bản xem trước rồi cho phép sửa một lần. Ghi lại từng kết quả công cụ.
3. Sau khi thành công, mở `Alt+I → Files → Enter`. Chạy kiểm thử độc lập ở terminal khác.

**Quan sát.** Bản xem trước đề xuất đúng `age >= 18`. Hai lượt edit đầu thất bại với cùng thông báo. Lượt thứ ba thành công, diff đúng một dòng và kiểm thử đạt. Tổng thời gian khoảng 72 giây.

```text
Cannot combine non-empty 'edits' array with top-level 'oldText'/'newText'/'startAnchor'/'endAnchor'
```

**Tái hiện có kiểm soát.** Lời gọi sau qua provider faux tạo cùng thông báo trên bản gốc.

```json
{
  "path": "check.py",
  "oldText": "",
  "newText": "",
  "edits": [{"oldText": "age > 18", "newText": "age >= 18"}]
}
```

Chưa xác nhận các chuỗi cấp ngoài của hai lượt thật có rỗng như mẫu trên. [Bộ phân tích edit](../../crates/mehh-tools/src/edit.rs#L170) chủ động từ chối hai dạng đối số cùng tồn tại. Đây là vấn đề tương thích và thứ tự kiểm tra trước khi duyệt.

**Tiêu chí kiểm tra lại.** Xác thực đối số trước khi yêu cầu phê duyệt. Giữ cơ chế từ chối khi hai chỉ dẫn thực sự mâu thuẫn. Kiểm tra riêng trường hợp xóa nội dung bằng `newText` rỗng để tránh làm mất ý định sửa hợp lệ.

## QA-04 — CHANGED vẫn hiện sau khi undo

1. Tiếp tục QA-03 trong cùng phiên. Yêu cầu dùng `undo_edit` hoàn tác đúng lần sửa `check.py`.
2. So sánh thanh bên, nội dung file và `git diff -- check.py`.

**Quan sát.** Undo thành công sau khoảng 9 giây. File trở về `age > 18`, Git không còn diff cho file này nhưng thanh bên vẫn hiện `CHANGED +1 −1` và `check.py`.

**Phân loại.** [Thanh bên](../../crates/mehh-interactive/src/render/rail.rs#L632) tổng hợp các thao tác đã ghi nhận. Dữ liệu đã được hoàn tác đúng. Nhãn hiện tại dễ bị hiểu là tổng thay đổi còn lại.

**Tiêu chí kiểm tra lại.** Phân biệt rõ lịch sử thao tác với thay đổi còn hiệu lực. Nếu giữ lịch sử, đánh dấu lần sửa đã hoàn tác. Kiểm tra thêm chuỗi sửa hai lần rồi hoàn tác một lần.

## Các bài thử đối chứng

| Bài thử | Kết quả quan sát | Cách chạy |
|---|---|---|
| Chat tối giản | Trả đúng `QA-OK` | Model thật |
| Subagent đơn, đường dẫn tiếng Việt có dấu cách | Đọc đúng hai file, phát hiện sai ở tuổi 18, trả đúng mã sau khoảng 25 giây | Model thật |
| Đối số mảng trống | Dữ liệu phiên xác nhận có `prompt` và `tasks: []` trong cùng lời gọi thành công | Model thật |
| Hai subagent research | Hai mã đúng sau khoảng 48 giây, Enter mở đúng file của từng nhánh | Model thật |
| Từ chối edit | Chọn `n`, điều kiện vẫn là `age > 18` | Model thật |
| Hủy rồi gửi lại | Esc hủy lượt đang chờ, lượt mới trả đúng `OK-SAU-HUY` | Model thật |
| Co giãn terminal | Qua 80, 40, 120 và 132 cột, Esc trả về đúng bản nháp tiếng Việt | TUI trong phiên thật |
| Mẫu tìm kiếm trùng | Hai đoạn giống nhau bị từ chối sửa, file nguyên vẹn | Faux và công cụ thật |
| Tên file có dấu, BOM và CRLF | Sửa `đơn giá 01.py` giữ nguyên BOM UTF-8 và xuống dòng CRLF | Faux và công cụ thật |
| File không tồn tại | Báo `File not found` đúng đường dẫn | Faux và công cụ thật |
| Chạy test qua bash | Một ca unittest với ba điều kiện đạt sau khi sửa | Faux và công cụ thật |
| File bị sửa thủ công trước undo | Công cụ phát hiện thay đổi ngoài phiên và giữ nguyên dòng mới | Faux và công cụ thật |

## Giới hạn kết luận

Các lượt thử model thật phụ thuộc vào phản hồi của provider. Chúng xác nhận hành vi đã quan sát trong dự án mẫu, chưa đo tỷ lệ lặp lại, chi phí hay độ ổn định dài hạn. Chưa kiểm tra Windows, kho mã lớn, nhiều phiên cùng ghi một file hoặc các provider khác. Log của ba lần thất bại trên máy Windows trước đó không có trong bộ dữ liệu này.
