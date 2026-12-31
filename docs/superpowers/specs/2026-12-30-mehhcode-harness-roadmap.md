# Mehhcode · Kế hoạch cải tiến toàn diện harness

Ngày 30/12/2026 · Bản đề xuất cho CLI Rust · Đối chiếu tại `871f04d` và các thay đổi cục bộ đang có.

[Tiến độ triển khai và kết quả kiểm thử](../plans/2026-12-30-mehhcode-status.md)

**Mục tiêu đầu tiên** là để người dùng giao một ca refactor liên crate, để phiên mở, rồi quay lại và biết ngay agent đã sửa gì, kiểm tra gì, còn rủi ro nào và có thể hoàn tác phần nào. Một việc nhỏ như đổi câu báo lỗi vẫn đi thẳng đến kết quả, không phát sinh lượt review tự động.

## Quyết định ưu tiên

| Đợt | Kết quả người dùng nhận được | Phần việc | Điều kiện chuyển tiếp |
|---|---|---|---|
| 0 | Mốc so sánh đáng tin và bản chạy mặc định giữ nguyên | [A0–A1 · Độ tin cậy và cấu hình](../plans/2026-12-30-mehhcode-01-coding-workflow.md) | Hết hai lỗi guardrail, kiểm thử cô lập được bản thường và bản benchmark |
| 1 | Refactor và debug có bằng chứng, có thể tiếp tục sau nén và xem trước khi undo | [A2–A5 · Làm việc với repo lớn](../plans/2026-12-30-mehhcode-01-coding-workflow.md) | Bài thử nhiều file tìm đúng chỗ cần sửa, test cũ mất hiệu lực sau edit, undo tôn trọng drift |
| 1, độc lập với A2 | Điều khiển được công việc đang chạy ngay trong terminal, phân biệt lệnh đang chạy và câu hỏi đang chờ | [B1–B3 · Trải nghiệm hằng ngày](../plans/2026-12-30-mehhcode-02-terminal-ux.md) | Không mất input, hủy đúng tác vụ, không che hộp thoại xin quyền |
| 1, độc lập với B | Dùng OpenAI Responses và GLM qua cấu hình hiện có, thấy được chi phí thực sự có thể tính | [C1–C3 · Giao thức và chi phí](../plans/2026-12-30-mehhcode-03-model-routing.md) | Replay 2 lượt đúng, không gửi dữ liệu riêng của model sang endpoint khác, giá chưa biết hiển thị rõ |
| 2 | Tùy biến workflow, tự chọn lúc cần model thứ hai, xem được lý do và giới hạn chi phí | [C4–C7 · Điều phối và đánh giá](../plans/2026-12-30-mehhcode-03-model-routing.md) | So sánh từng bước với chính Mehhcode chạy một model trên cùng bài thử |
| 2, tách riêng | Theo dõi và dừng tiến trình nền có giới hạn trong phiên | [B4 · Terminal chạy nền](../plans/2026-12-30-mehhcode-02-terminal-ux.md) | Chỉ mở trên backend Active đã qua thử nghiệm dọn cây tiến trình. Windows hiện kiểm tra từ chối chuyển nền và giữ foreground |

**Nếu chỉ làm một đợt**, chọn A0–A4, B1 và C1. Dùng một model để đánh giá riêng phần tìm kiếm, bàn giao và xác minh. B4 có rủi ro cao vì lệnh còn sống sau khi tool trả về. C6 phát sinh chi phí khi gọi thêm model. Hai phần này cần công tắc riêng.

### Trình tự thực hiện

- **Đường chính** đi từ A0 → A1 → A2, A3, A4 → C4 → C5 → C6 → C7. C4 cũng cần C3. Chốt fixture và điều kiện so sánh C7 trước khi thử nghiệm C6. A5 có thể làm ngay sau A0.
- **Nhánh terminal** đi từ B1 tới B2 và B3. B4 cần B3 có bằng chứng dọn process và A4 biết loại trạng thái đang chạy khỏi kết quả xác minh. **Nhánh model** gồm C1, C2 và C3 có thể làm riêng sau A0.
- **Điểm cần phối hợp** nằm ở `agent_session/mod.rs`, `agent_session/prompt.rs`, `ToolRuntimeOptions` và `interactive/commands/mod.rs`. Tách thay đổi theo từng mục, ghép lần lượt và chạy guardrail sau mỗi lần ghép. Mỗi mục có thể dừng phát hành riêng nếu không đạt tiêu chí.

## Từ nhu cầu đến hành vi có thể kiểm tra

| Tham chiếu | Điều đáng học | Mehhcode hiện có | Việc còn thiếu và cách đo |
|---|---|---|---|
| [Claude Code · thực hành](https://code.claude.com/docs/en/best-practices), [checkpoint](https://code.claude.com/docs/en/checkpointing) | Khoanh vùng, lập kế hoạch khi cần, sửa và xác minh, có đường lui | `analyze`, `grep`, planner, `VerificationState`, `/undo`, `/handoff` | A2–A5 nối caller, test và phạm vi thay đổi. Đo tìm đúng file trong 5 kết quả đầu, số lần mở file, tỷ lệ báo đã kiểm tra sai |
| [GitHub Copilot Fusion](https://docs.github.com/en/copilot/concepts/models/copilot-fusion) | Tùy độ khó có thể đi một model, nhờ chấm bản nháp hoặc phản biện. Giữ lịch sử chính ổn định để tận dụng cache | `LeadWorkerManager` chọn theo lượt và cứu khi lỗi. Có `research`, `coding`, `review`, `planner`, `evaluator` | C5–C6 thêm quyết định dựa trên bằng chứng, một người ghi, phản biện chỉ đọc, có thể bỏ qua. Đo số cuộc gọi thêm, lỗi thực sự bắt được và chi phí mỗi bài giải đúng |
| [Copilot CLI · terminal](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference) | Phân tách tương tác shell, theo dõi việc dài và xếp hàng đầu vào | Shell stream, timeout, sandbox, lưu phần output dài, cơ chế hủy | B1–B4 thêm xem log, dừng đúng việc và tiến trình nền. Đo thời gian từ thao tác hủy tới khi cây tiến trình biến mất |
| [Codex · vòng lặp agent](https://openai.com/index/unrolling-the-codex-agent-loop/), [OpenAI · reasoning](https://developers.openai.com/api/docs/guides/reasoning) | Giữ phần đầu prompt ổn định, phát lại đúng thứ tự từng mục của Responses, giữ `phase` khi có | `store=false`, item reasoning mã hóa, ID tool, cache và OAuth | C1 bổ sung vòng đi về của `phase`. A3 kiểm tra tiền tố và cặp call/result. Đo tỷ lệ cache đọc theo cùng model và tỷ lệ kết thúc sớm |
| [OpenCode · agents](https://opencode.ai/docs/agents/), [quyền](https://opencode.ai/docs/permissions/) | Vai trò có model, giới hạn và công cụ riêng, dùng lại được ở nhiều repo | Skills, prompt template, `models.json`, `settings.json`, MCP stdio, giới hạn quyền theo phiên | C4 cho phép cấu hình có tên, xuất cấu hình hiệu lực đã lọc bí mật. Kiểm tra project không thể tự chọn endpoint hay tăng quyền |
| [OpenCode · providers](https://opencode.ai/docs/providers/), [Z.AI · cấu hình](https://docs.z.ai/devpack/latest-model), [cách tính mức sử dụng](https://docs.z.ai/devpack/overview) | Dùng endpoint tương thích, lựa chọn model theo công việc và chi phí thực đo | `openai-completions`, `ModelCost`, nhận diện một số dòng GLM, `SessionUsageLedger` | C2–C4 kiểm tra tương thích, phân biệt giá token và gói thuê bao. Chỉ tuyên bố tiết kiệm khi đo được chi phí trên bài giải đúng |
| [Hermes Agent · TUI](https://hermesagent.com/docs/user-guide/tui), [CLI](https://hermesagent.com/docs/user-guide/cli) | Nhập sớm khi đang khởi động, quản lý hàng đợi, xem việc đang chạy, từ chối kèm hướng mới | Dock, bộ đếm steering/follow-up, transcript, picker, preview dán, phê duyệt | B1–B3 cho xem và hủy từng mục, điều hướng tới lỗi, thao tác khi bận. Đo số phím, độ trễ gõ và tính ổn định ở terminal hẹp |

Các điểm mạnh trong bảng của người dùng là tiêu chí thiết kế. Chưa có phép thử đối đầu chứng minh thứ hạng. Fusion là cơ chế điều phối, còn thao tác shell thuộc Copilot CLI. Ở đây Hermes được hiểu là Hermes Agent của Nous Research.

## Đọc trực tiếp mã nguồn Claude Code được cung cấp

[Kho 777genius](https://github.com/777genius/claude-code-source-code-full) tự mô tả là mirror của một bản chụp từ source map. Các liên kết dưới đây cố định ở `021277ac`. Đây là quan sát về bản chụp, có thể khác sản phẩm hiện hành. Chỉ lấy ý tưởng hành vi và viết kiểm thử riêng cho Rust.

| Vị trí đã đọc | Cơ chế quan sát được | Quyết định tại Mehhcode |
|---|---|---|
| [query.ts](https://github.com/777genius/claude-code-source-code-full/blob/021277ac7bad4954e7806e5a9bfc122a533607e2/src/query.ts#L367-L405) và [toolResultStorage.ts](https://github.com/777genius/claude-code-source-code-full/blob/021277ac7bad4954e7806e5a9bfc122a533607e2/src/utils/toolResultStorage.ts#L369-L395) | Áp ngân sách cho kết quả tool trước khi gửi. Ghi nhớ preview đã dùng để tránh làm xáo trộn phần đầu lịch sử | A3 giữ preview đã đưa vào lịch sử, dùng `SessionSpillRegistry` và cơ chế context edit đang có. Đo byte trước khi đổi ngưỡng |
| [StreamingToolExecutor.ts](https://github.com/777genius/claude-code-source-code-full/blob/021277ac7bad4954e7806e5a9bfc122a533607e2/src/services/tools/StreamingToolExecutor.ts#L103-L150) và [vòng phát tiến độ](https://github.com/777genius/claude-code-source-code-full/blob/021277ac7bad4954e7806e5a9bfc122a533607e2/src/services/tools/StreamingToolExecutor.ts#L408-L456) | Xét an toàn đồng thời theo đầu vào, có rào cho thao tác tuần tự. Tiến độ và kết quả kết thúc đi hai nhịp | A3/B1 giữ `ReadLimits` và speculative reads hiện tại. Cho xem tiến độ sớm, giữ thứ tự kết quả và chặn ghi vượt đọc |
| [compact.ts](https://github.com/777genius/claude-code-source-code-full/blob/021277ac7bad4954e7806e5a9bfc122a533607e2/src/services/compact/compact.ts#L526-L565) | Ghép lại tệp liên quan, trạng thái agent và kế hoạch sau nén | A3 tái sử dụng `RecentFilesTracker`, MOIM và bằng chứng kiểm thử. Chỉ phục hồi phần còn thiếu, ưu tiên đường dẫn hợp lệ |
| [fileHistory.ts](https://github.com/777genius/claude-code-source-code-full/blob/021277ac7bad4954e7806e5a9bfc122a533607e2/src/utils/fileHistory.ts#L347-L432) | Tách xem khả năng phục hồi, thống kê thay đổi và thao tác phục hồi | A5 xem phạm vi giao dịch cuối và phát hiện thay đổi ngoài agent trước khi undo. Chưa cam kết phục hồi toàn bộ phiên hoặc lệnh shell |
| [runAgent.ts](https://github.com/777genius/claude-code-source-code-full/blob/021277ac7bad4954e7806e5a9bfc122a533607e2/src/tools/AgentTool/runAgent.ts#L487-L505) và [tham số ngữ cảnh](https://github.com/777genius/claude-code-source-code-full/blob/021277ac7bad4954e7806e5a9bfc122a533607e2/src/tools/AgentTool/runAgent.ts#L715-L742) | Phân giải bộ tool theo vai trò và ranh giới ngữ cảnh khi khởi chạy agent | C6 dùng lại `SubagentTool` và policy của cha. Reviewer chỉ thấy mục tiêu, phần thay đổi và bằng chứng cần thiết |

## Bằng chứng từ Mehhcode

| Quan sát tại cây làm việc ngày 30/12 | Hệ quả cho thiết kế |
|---|---|
| [analyze.rs](../../../crates/mehh-tools/src/analyze.rs#L643) chỉ cho `query` khi biên dịch `map` hoặc `bundle` phù hợp. [system_prompt.rs](../../../crates/mehh-coding-agent/src/system_prompt.rs#L247) cũng kiểm tra cờ này | Dùng cùng một quyết định cho schema, ví dụ, prompt và thực thi. Giữ trần bản đồ 6.000 byte |
| [verification_state.rs](../../../crates/mehh-coding-agent/src/verification_state.rs#L730) chặn nhắc kiểm thử và handoff nâng cao theo biến thể build. [harness_policy.rs](../../../crates/mehh-coding-agent/src/harness_policy.rs#L147) đã có giới hạn một lần nhắc trên Guided | Phân biệt kiểm tra nhanh L1, test trực tiếp và lời nhắc. `/handoff` cơ bản đã chạy, phần cần đưa ra bản thường là dữ liệu bằng chứng |
| [lead_worker.rs](../../../crates/mehh-coding-agent/src/lead_worker.rs#L95) và [subagent/runner.rs](../../../crates/mehh-coding-agent/src/subagent/runner.rs#L39) có chọn vai trò, ngưỡng cứu và cơ chế bám model. [subagent/mod.rs](../../../crates/mehh-coding-agent/src/subagent/mod.rs#L471) cho evaluator dùng shell | Giữ cách chạy cũ khi không chọn workflow. Reviewer tự động dùng `review`, cấm shell và công cụ ghi, kể cả qua proxy |
| [openai_responses.rs](../../../crates/mehh-ai/src/openai_responses.rs#L289) tạo lại message từ text và [lưu ID khi đóng item](../../../crates/mehh-ai/src/openai_responses.rs#L1235) nhưng chưa thấy đường vòng về của `phase` | Test dữ liệu SSE → JSONL v3 → request tiếp theo trước khi sửa. Giữ nguyên nội dung cũ nếu không có `phase` |
| [model_discovery.rs](../../../crates/mehh-ai/src/model_discovery.rs#L638) xét ranh giới tên GLM, nhưng [family_defaults](../../../crates/mehh-ai/src/model_discovery.rs#L729) và [openai.rs](../../../crates/mehh-ai/src/openai.rs#L196) dùng tiền tố rộng | Kiểm tra trường hợp `glm-50` và alias có namespace, thống nhất nhận diện trước khi khuyến nghị preset GLM |
| [bootstrap.rs](../../../crates/mehh-cli/src/bootstrap.rs#L455) gắn ledger ở đường bench print. [TUI](../../../crates/mehh-interactive/src/events/signals.rs#L122) cộng usage từ message. [Ledger](../../../crates/mehh-coding-agent/src/usage_ledger.rs#L17) phân biệt năm loại cuộc gọi | Đối soát bằng fixture có agent con và compact. Không cộng cả tổng ledger lẫn tổng message cho cùng một lượt |
| [AgentSession](../../../crates/mehh-coding-agent/src/agent_session/mod.rs#L2314) có hai hàng đợi. [Render](../../../crates/mehh-interactive/src/render.rs#L953) hiển thị số mục. [SubagentControl](../../../crates/mehh-coding-agent/src/subagent_control.rs#L90) đã có list, steer, kill | Đưa thao tác đến người dùng ngay khi bận. Tránh một registry thứ hai cho agent con |

Đọc cùng [phạm vi v0.1](../../../SCOPE.md), [thiết kế benchmark](2026-12-20-dual-core-benchmark-harness-design.md), [kế hoạch Anthropic 16/12](../plans/2026-12-16-anthropic-harness-upgrades.md) và [thiết kế tối ưu 27/12](2026-12-27-mehhcode-comprehensive-optimization-design.md). Tiếp tục dùng các hạng mục tối ưu CPU, sandbox, web và cache ở thiết kế 27/12 khi số đo liên quan xấu đi. Chưa đưa nhiều agent ghi song song, RPC, MCP HTTP, provider Copilot hay daemon vào đợt này.

### Kết luận sau khi đối chiếu lại ngày 30/12

Bốn tài liệu là đề xuất triển khai. Đã rà 17 mục, 13 trang tài liệu sản phẩm và 8 đoạn mã trong 6 file của snapshot nêu trên. Các giới hạn ngân sách, ngưỡng kích hoạt và tên lệnh mới do kế hoạch này đề xuất. Chưa có kết quả so sánh chất lượng giữa các harness.

| Điểm dễ triển khai sai | Bằng chứng trong repo và quyết định |
|---|---|
| A1–A4 · Bật workflow nhưng tính năng không chạy | [Auto chọn Minimal cho Frontier](../../../crates/mehh-coding-agent/src/harness_policy.rs#L57). Muốn thử đầy đủ phải ghi rõ Guided, giữ trần quyền. Không thay profile ngầm. Khởi tạo tính năng trước khi tạo tool |
| A3–A5 · Nhầm lịch sử với trạng thái có thể khôi phục | [Recent files](../../../crates/mehh-coding-agent/src/agent_session/prompt.rs#L1681) được lọc trước khi lưu. [Chuyển phiên](../../../crates/mehh-coding-agent/src/agent_session/mod.rs#L2225) xóa undo stack. Tách test request, JSONL và handoff |
| B1–B2 · Sai phiên, mất hoặc gửi lặp tin | [Callback TUI](../../../crates/mehh-interactive/src/events/tasks.rs#L1088) chuyển event chưa có generation. [Loop có thể hoàn trả tin](../../../crates/mehh-agent/src/agent_loop.rs#L240) chưa gửi. Gắn ID từ nguồn phát và giữ qua khôi phục |
| B3–B4 · Bật chạy nền khi sandbox chỉ bảo vệ một phần | [windows-restricted-token](../../../crates/mehh-sandbox/src/backend/windows.rs#L2068) trả Partial, trong khi [is_enforced](../../../crates/mehh-sandbox/src/policy.rs#L305) vẫn trả true. Windows hiện chỉ triển khai dừng và xem foreground. Không dùng trạng thái đã khởi chạy làm bằng chứng test đạt |
| C1–C3 · Test không phân biệt được hai hành vi | [Responses](../../../crates/mehh-ai/src/openai_responses.rs#L1028) chỉ đóng item đã có slot. Với [GLM](../../../crates/mehh-ai/src/model_discovery.rs#L729) cần so giới hạn đầu ra. [Giá trống](../../../crates/mehh-coding-agent/src/models_config.rs#L887) có thể thành 0 trước khi đến ledger |
| C4–C6 · Model phụ có thể là chính lead hoặc gọi quá trần | [Review mặc định chọn lead](../../../crates/mehh-coding-agent/src/subagent/runner.rs#L39), [child có thể gọi thêm](../../../crates/mehh-coding-agent/src/subagent/runner.rs#L2114) và [HTTP có retry](../../../crates/mehh-ai/src/sse_driver.rs#L203). Kiểm tra đích thực và số request trên HTTP giả. Chỉ đếm file từ mutation có nguồn rõ ràng |
| C7 · Kết quả thử bị gộp sai | Đã tái hiện với sidecar v1 giả. `validate_sidecar` giữ `workflow` nhưng [chuẩn hóa](../../../tools/bench/run.py#L1219) và [ghép reward](../../../tools/bench/run.py#L1277) đều làm mất trường này. Trước chấm bắt buộc `solved=null`. Sau chấm thiếu reward là thiếu dữ liệu, reward 0 là bài trượt |

## Trải nghiệm mục tiêu

Các tên lệnh và ví dụ giao diện dưới đây là **đề xuất**, chưa phải tính năng đã phát hành.

### Ca 1 · Đổi một kiểu dữ liệu dùng chung

1. Chạy `mehh --workflow code --harness-profile guided`, yêu cầu đổi kiểu kết quả của một tool. Agent xác định định nghĩa, caller và test qua bản đồ repo, tìm theo tên và đọc có trọng tâm. Nhãn “có thể liên quan” áp dụng cho kết quả tìm theo văn bản.
2. Agent nêu phạm vi, điều cần giữ và lệnh xác minh. Nếu đang ở chế độ chỉ chat, dừng ở bản kế hoạch. Với phạm vi đã cho phép, tạo test tái hiện, sửa theo nhóm file liên quan và chạy lại.
3. Sau `/compact` trong phiên tin cậy, kiểm tra request tiếp theo có danh sách tệp hợp lệ tối đa một lần. Giữ mục tiêu và việc còn mở. Khi có edit mới, kết quả cũ mất hiệu lực.
4. Xem kết quả lệnh gần nhất ở `/session`. Chạy `/undo --preview` ngay trong phiên này. Nếu người dùng đã sửa file thì phải báo xung đột.
5. Chạy `/handoff` sang phiên mới. Chuyển ghi chú và bằng chứng lịch sử đã lọc. Không đánh dấu bản mới đã qua test, không cho phiên con hoàn tác giao dịch của phiên cha.

### Ca 2 · Debug trong khi terminal đang bận

Một test treo. Người dùng mở `/jobs`, xem phần log liên quan đã lọc, dừng đúng lệnh rồi chuyển hướng agent sang test hẹp hơn. Enter khi bận vẫn gửi steering ở ranh giới an toàn kế tiếp. `/follow-up` giữ việc cho sau lượt. `/queue` cho biết mục nào còn có thể hủy. Có thể từ chối lệnh và nhập chỉ dẫn thay thế ngay tại hộp thoại.

```text
mehh · code       1 shell · 1 review       context 38%       cost unknown
  shell   #7   00:41   running    cargo test …       [tail] [stop]
  review  #8   00:09   reading    3 files            [open] [stop]
  checks       failed → edited → retest needed
  next         1 steering · 1 follow-up
› Chỉ chạy lại test vừa lỗi
  Enter steer    /follow-up later    /jobs inspect    /queue manage
```

Đây là minh họa trạng thái, không phải số liệu chạy thật. Ở terminal hẹp ưu tiên phê duyệt, ô nhập, lỗi và nút hủy. Có lối điều khiển chỉ bằng phím. Dùng nhãn chữ bên cạnh màu, giữ con trỏ khi resize, hỗ trợ tiếng Việt có dấu và đường dẫn dài Windows.

### Ca 3 · Chọn cách phối hợp model

| Workflow mới | Quy tắc | Khi thiếu điều kiện |
|---|---|---|
| `default` | Đường chạy hiện nay, gồm cả `--worker-model` và `--lead-turns` nếu đã đặt | Không tự thêm review hoặc đổi provider |
| `code` | Bật tìm theo truy vấn, nhắc test và handoff nâng cao theo profile. Giữ cách chọn lead/worker cũ | Minimal tiếp tục tối giản. Báo phần bị chặn trong `/workflow` |
| `economy` | Chạy một model được chọn rõ, có thể là GLM qua cấu hình global. Tắt mọi vai trò tự phát sinh do workflow | Thiếu model đã chỉ định thì báo cấu hình sai trước khi gọi API. Thiếu giá thì báo không rõ chi phí |
| `adaptive` | Giữ lead cố định làm người sửa. Việc đơn giản đi thẳng. Sau thay đổi từ 3 file code xác định do agent sửa trở lên hoặc có chuỗi test lỗi → sửa → chạy lại cùng ca, mời một worker khác đọc phản biện nếu đủ điều kiện | Thiếu model khác, quyền hoặc ngân sách thì giữ lead, ghi lý do bỏ qua |
| `deep` | Có thể dùng một lượt khảo sát chỉ đọc trước khi sửa khi chọn `--survey`, rồi một lượt review sau thay đổi. Tối đa hai lần gọi phụ tự động cho cả prompt | Thiếu ngân sách thì ưu tiên review. Nếu reviewer không trả bằng chứng, báo chưa xác minh |

Ngưỡng 3 file và số lượt là giả thuyết ban đầu để đo. Mỗi cuộc gọi phụ tự động chỉ có một lần suy luận, không dùng vòng gọi tool không giới hạn. Khi cần thêm dữ kiện, model chính dùng công cụ được phép. Thiết kế tận dụng mô hình một người ghi, không gửi toàn bộ lịch sử cho model khác. Chỉ dùng model được chỉ định tường minh bằng CLI hoặc cấu hình global. Khi chuyển nhà cung cấp, cần cho phép rõ ràng cặp nguồn và đích. Project không được cấp quyền đó. Mỗi lượt phụ tối đa 1.024 token đầu ra, 8 KiB dữ kiện và 30 giây. Nếu có phản biện, lượt lead xem xét tiếp vẫn tính vào tổng chi phí. Đây là trần cho cuộc gọi phụ tự động. Lead, compact và các tác vụ khác vẫn được tính riêng.

## Đường cơ sở và cách quyết định phát hành

Đo cục bộ Windows, debug, ngày 30/12/2026. Đây là cây làm việc có sửa đổi, chưa phải mốc benchmark đã đóng băng.

| Kiểm tra đã chạy | Kết quả | Mốc đề xuất |
|---|---|---|
| `cargo test -p mehh-cli --test anti_drift_guardrails --test workspace_guardrails --test wiring_contracts --no-fail-fast` | 22/23 anti-drift, 28/29 workspace, 8/8 wiring. Tên MCP bị dò trong `code_only` đã che string. `AGENTS.md` 1.720 byte, trần 1.600 | 0 lỗi, không nới assertion |
| `python -m unittest discover -s tools/bench -p 'test_*.py'` | 54/54 qua | Toàn bộ test cũ và mới qua |
| `cargo test -p mehh-interactive --lib cleanup_measure_frame_render -- --ignored --nocapture` | Đo lại 3 lượt × 20 mẫu, 10.000 dòng, 100×30. Trung vị các median hot **1,417 ms**, cold **138,206 ms**. Các p95 hot 1,649 / 1,488 / 1,557 ms và cold 144,530 / 141,034 / 139,371 ms | Hot median ≤ 2 ms. Chưa đo độ trễ gõ phím. Không suy ra cải thiện từ dao động các lần chạy |
| `python tools/bench/run.py run --stage A --suite harbor --variant mehh` | Dry-run tạo hai biến thể frontier và standard. Manifest `BLOCKED` | Chưa có solve rate, mức tiết kiệm hay kết luận thắng model nào |

**Kiểm tra hồi quy đã chạy ở lần đối chiếu này** gồm 214 test Rust đạt, 0 lỗi trong các nhóm chọn lọc bên dưới. Một microbenchmark undo bị bỏ qua theo mặc định. Số này tách riêng khỏi 60 guardrail/wiring, 54 test Python và ba lượt đo render. Các test tính năng mới trong kế hoạch vẫn cần được viết. Đã đối chiếu danh sách test bằng `-- --list` cho từng target. Bộ lọc `bench_summary` không khớp test nào ở binary CLI, nên lệnh dưới dùng đúng tên test hiện có.

| Lệnh tái lập trên Windows | Đạt |
|---|---:|
| `cargo test -p mehh-tools --lib -- repo_map undo_edit::tests windows_process_tree windows_job_handle test_bash_streams_updates` | 32 |
| `cargo test -p mehh-agent --lib -- speculative finish_turn partitions_parallel queue` | 11 |
| `cargo test -p mehh-coding-agent --lib -- dc_gate dc_handoff usage_ledger lead_worker subagent_control recent_files queue handoff agent_session::tests::compaction verification_state` | 66 |
| `cargo test -p mehh-interactive --lib -- queue approval undo handoff busy_submission` | 24 |
| `cargo test -p mehh-ai --lib -- openai_responses model_discovery transform_messages openai_preserves_thinking prompt_cache` | 66 |
| `cargo test -p mehh-cli --bin mehh -- bootstrap dc_summary_invalid_bench_trial_env_returns_zero` | 15 |

**Đánh giá từng bước**

1. **Không gọi API.** Dùng `FauxProvider`, SSE giả lập và repo tạm. Ghi số lượt, số call/model, kích thước prompt, cache, việc hủy, call/result thiếu và sai trạng thái. Cần 0 lần vượt quyền, mất input, báo test xanh sai hoặc còn tiến trình mồ côi. Dữ liệu giả chỉ kiểm tra cơ chế.
2. **So sánh có đối chứng.** Giữ nguyên commit nền, model, prompt, giới hạn, sandbox và bài thử giữa hai vế. Trong ma trận workflow riêng, dùng Guided ở cả hai vế. So `default` với `code` khi cùng chạy một lead. So `code` một lead với `adaptive` có worker chỉ phản biện. So `adaptive` với `deep` cùng cặp model, sau đó bật riêng `--survey` để đo tác dụng khảo sát. Báo số lần workflow thực sự kích hoạt. Đo GLM một model thành nhánh riêng. Đổi model và workflow đồng thời sẽ làm mất khả năng quy kết nguyên nhân.
3. **Dữ liệu thật khi đủ điều kiện.** Theo [manifest](../../../tools/bench/manifest.json) và [quy trình hiện tại](../../../tools/bench/README.md), chốt Harbor, FreeHand, revision/digest, 20 bài dev chia đều bugfix, retrieval, shell và multifile, ID 50 Terminal-Bench + 50 SWE-bench Verified, gói giữ kín 10 bài, giá, ngân sách và ngưỡng được duyệt. Chạy ba vòng theo cặp, giữ kín holdout tới `3-final`. Chỉ verifier độc lập quyết định solved. `incomplete_calls` phải bằng 0.
4. **Quyết định.** Báo riêng từng nhóm và chênh lệch theo cặp, số bài chuyển từ trượt sang đạt và ngược lại, latency p50/p95, token vào mới/đọc cache/ghi cache/ra, tổng chi phí tất cả lượt chia số bài đạt. Không chia khi mẫu số bằng 0. Gói thuê bao báo credit riêng. Phương án tiết kiệm cần giảm chi phí mà vẫn đạt ngưỡng chất lượng, phương án review cần tăng số bài đúng đủ bù phần chi phí theo ngưỡng đã duyệt. Giữ opt-in nếu chưa đủ bằng chứng.

**Quay lui** bằng cách tắt việc nền, đợi dọn cây tiến trình và khởi tạo phiên mới với `default`. Dùng lại đường đọc JSONL v3. Nếu C1 hoặc C2 hồi quy giao thức, quay về bản phát hành trước vì lựa chọn workflow không tắt thay đổi của adapter. Giữ nguyên manifest và lịch sử benchmark.
