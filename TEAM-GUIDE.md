# Hướng dẫn vận hành team — T3 Code (`D:\Mehhcode`)

Tài liệu này hướng dẫn dùng team; cấu hình chuẩn nằm ở `TEAM.md`. Routing chỉ dùng **ChatGPT Plus (Codex)** + **OpenCode free** — Antigravity đã hết gói Pro từ 2026-12-18 nên không còn trong team. Reviewer phải khác model family với builder, Lead bắt buộc viết SPEC/chia task/nghiệm thu, mỗi task một thread/worktree/PR, Dispatcher không viết code. Phân việc theo token: **việc ít token (quyết định/khó hẹp) → GPT; việc nhiều token/dễ/bulk → OpenCode free làm mặc định.**

## 1. Đã cài những gì

| Thứ | Ở đâu |
|---|---|
| Đội hình + routing + snippet | `D:\Mehhcode\TEAM.md` |
| Prompt setup để copy-paste | `D:\Mehhcode\TEAM-SETUP-PROMPT.md` |
| Quy tắc agent (ưu tiên fastsh) | `D:\Mehhcode\AGENTS.md` |
| MCP `fastsh` cho T3 Code | `C:\Users\Admin\.t3\userdata\settings.json` |

Provider/model đang dùng trong team:
- **Codex (ChatGPT Plus)**: `gpt-6.3-astra`, `gpt-6.2-sol` (`gpt-6.1-terra`, `gpt-6-luna` có trong picker nhưng không dùng — xem mục 2)
- **OpenCode (free)**: `opencode/deepseek-v4.1-flash-free`, `opencode/muse-ember-1.1-free`, `opencode/nemotron-3.5-lightning-free`, …
- **Không dùng nữa**: Antigravity/Gemini mọi model (hết Pro 2026-12-18; `gemini-4-hydrogen` còn hiện trong picker cũng không assign)
- **Không dùng**: Claude provider (tắt), Grok Build (tắt), Muse/Pi/Kiro/fx (tắt), `claude-opus-5-5` / `claude-sonnet-5-5` (quota ít).

## 2. Đội hình

| Vai trò | Nền tảng/quota | instanceId | model | options | runtimeMode | Ghi chú |
|---|---|---|---|---|---|---|
| Dispatcher | OpenCode free | `opencode` | `opencode/deepseek-v4.1-flash-free` | `variant: "max"` | `full-access` | Thread chính. Triage, viết brief, follow-up, báo cáo. **Không code/không review.** |
| Ops/checks | OpenCode free | `opencode` | `opencode/nemotron-3.5-lightning-free` | — | `full-access` | Disk/RAM/test/deps. Một thread/lần; paste output nguyên văn. |
| Lead | **ChatGPT Plus** | `codex` | `gpt-6.3-astra` | `reasoningEffort: "high"` | `full-access` | Chỉ deciding tokens (ít token): viết SPEC, chia task 1-thread, **playtest/acceptance diff Builder B**, nghiệm thu cuối mọi diff. 1 thread Lead. |
| Builder A (task khó, ít token) | **ChatGPT Plus** | `codex` | `gpt-6.2-sol` | `reasoningEffort: "xhigh"` | `full-access` | Logic khó/security/parser/architecture scope hẹp, ít token. Worktree riêng, **1 task/thread/PR**. Tối đa 1 Sol builder, chạy tuần tự với Lead. Khó mà nhiều token → Builder B first pass trước. |
| Builder B (task thường/nhiều token/song song) | OpenCode free | `opencode` | `opencode/muse-ember-1.1-free` | `variant: "high"` | `full-access` | Mặc định gánh việc nhiều token, dễ/lặp/bulk, hoặc song song với 1 Codex. Worktree riêng, **1 task/thread/PR**. Yếu ở điểm khó → lát cắt đó lên Sol `xhigh`. |
| Reviewer (diff Codex) | OpenCode free | `opencode` | `opencode/deepseek-v4.1-flash-free` | `variant: "max"` | `full-access` (read-only) | Chỉ review diff do Sol build; tối đa 3 vòng; không edit. |
| Playtester/Reviewer (diff Builder B) | ChatGPT Plus (dùng thread Lead) | `codex` | `gpt-6.3-astra` | `reasoningEffort: "high"` | `full-access` | Lead Astra playtest/acceptance diff Muse Ember — khác family, không mở thread Codex riêng. |
| Copywriter | OpenCode free | `opencode` | `opencode/deepseek-v4.1-flash-free` | `variant: "max"` | `full-access` | Docs, README, PR text, changelog. Fallback Muse Ember `high`. Không dùng ChatGPT. |
| Escalation builder | **ChatGPT Plus** (tuần tự) | `codex` | `gpt-6.2-sol` | `reasoningEffort: "xhigh"` | `full-access` | Khi Builder B yếu ở điểm khó/Sol yếu; Sol chỉ xử lý lát cắt khó đã khoanh vùng bằng brief nhỏ, ít token, khi slot Codex trống; bulk quay về OpenCode; diff sau đó do DeepSeek review + Lead nghiệm thu. |

Fallback:
- ChatGPT Plus hết/lụt quota → dừng mọi thread Codex mới (Lead/Builder A/Escalation); OpenCode free chạy tiếp (Builder B/Reviewer/Copywriter); diff queue chờ Lead nghiệm thu khi reset hoặc human duyệt trực tiếp (security-critical nên chờ reset/human).
- OpenCode free lỗi/hết với model đang dùng → dừng role đó (Builder B/Reviewer/Copywriter); chỉ đẩy critical path sang Codex tuần tự nếu ChatGPT còn dư, không thì chờ reset.

Không dùng/tránh:
- Antigravity/Gemini: hết Pro, không assign (kể cả Hydrogen còn trong picker).
- `codex/gpt-6.1-terra`: chậm/đắt hơn Sol xhigh (CAI 48.6 @ $1.53 vs 49.8 @ $0.90).
- `codex/gpt-6-luna`: yếu.
- `codex/gpt-6.2-sol` `max` cho agentic code.
- `codex/gpt-6.3-astra` `max`/`persistent` mặc định.

## 3. Chia quota ChatGPT Plus vs OpenCode free

ChatGPT Plus dùng chung allowance giữa ChatGPT và Codex (ước tính 5h: GPT-6.3 Astra 18–150 local messages, GPT-6.2 Sol 17–180; xem `Settings > Usage`).

| Nền tảng | Gánh những gì | Số thread nặng tối đa |
|---|---|---|
| ChatGPT Plus (Codex) | **Việc ít token:** Lead Astra high (SPEC/chia task/nghiệm thu/playtest) + Builder A/Escalation Sol xhigh (lát cắt khó hẹp), **tuần tự** | **1 thread Codex tại một thời điểm** (Lead hoặc Sol) |
| OpenCode free | **Việc nhiều token/dễ/bulk (mặc định):** Dispatcher + Ops + Builder B (Muse Ember high) + Reviewer first-pass diff Codex (DeepSeek max) + Copywriter (DeepSeek max) | Builder B song song được với 1 Codex = 2 heavy max |
| Antigravity | — (hết Pro, không dùng) | 0 |

Token routing theo loại việc:

| Loại việc | Nền tảng gánh |
|---|---|
| Ít token, quyết định (SPEC/chia task/acceptance/verdict) | GPT — Lead Astra `high` |
| Ít token, khó hẹp | GPT — Builder A Sol `xhigh` |
| Nhiều token / dễ / lặp / bulk / dài | OpenCode free (mặc định) |
| Nhiều token + khó | OpenCode first pass thu hẹp → GPT lát cắt khó → OpenCode phần bulk còn lại |

Quy tắc cứng:
1. Chỉ **1 thread Codex Astra** (Lead). Không có Astra builder/reviewer thread riêng.
2. Tối đa **1 Sol builder** cùng lúc; mọi Sol (Builder A + Escalation) đều tuần tự với Lead.
3. **Không chạy 2 thread Codex cùng lúc** (Astra + Sol) — ngoại lệ duy nhất khi bạn xác nhận usage còn room tường minh cho lần đó.
4. **Reviewer khác model family với builder:** diff Sol → DeepSeek (OpenCode) review; diff Muse Ember → Lead Astra playtest/acceptance. Không để cùng model vừa build vừa là reviewer độc nhất.
5. Builder yếu → escalate **Sol `xhigh`** trên Codex bằng brief nhỏ hơn (tuần tự khi slot Codex trống), không mở Codex song song.
6. Copywriter = **DeepSeek Flash `max`** (fallback Muse Ember `high`) trên OpenCode; không dùng ChatGPT.
7. Không dùng `max`/`persistent` mặc định cho Codex; Lead chỉ `high`, Sol chỉ `xhigh`.
8. Máy 8 GB RAM: tối đa 2 thread nặng cùng lúc (1 Codex + Builder B); nếu 2 builder chạy thì queue review/acceptance/copywriter sau.
9. **Một task = một thread = một worktree = một PR/branch.** Không gộp nhiều task vào một brief/thread.
10. **Dispatcher không code**; **Lead bắt buộc** viết SPEC, chia task, nghiệm thu cuối.
11. **Token guard:** brief giao GPT bắt buộc ghi token class = ít + scope hẹp. GPT thread phình scope vào bulk → dừng, chuyển bulk sang OpenCode, GPT chỉ giữ điểm quyết định/khó. Không giao việc nhiều/dễ cho GPT "cho chắc".

## 4. Vì sao chọn vậy (Artificial Analysis)

- Astra `high`: 61 @ $1.95 — Lead.
- Sol `xhigh`: 56 @ $0.65, CAI 49.8 @ $0.90 — Builder A/Escalation.
- Các role khối lượng lớn (Builder B, review diff Codex, copywriter, ops, dispatcher) chuyển sang OpenCode free ($0) sau khi Antigravity hết Pro — đánh đổi: review diff Codex giờ do DeepSeek (OpenCode) làm thay vì model Gemini mạnh hơn trước đây; Lead Astra vẫn là cổng nghiệm thu cuối.
- ChatGPT Plus quota dùng chung → Codex chỉ giữ Lead + Builder A/Escalation tuần tự, không mở thêm Codex reviewer/copywriter.
- Token là đơn vị hiếm của GPT: việc ít token (quyết định/khó hẹp) dùng GPT để mua chất lượng ở điểm đáng tiền nhất; việc nhiều token/dễ và cả phần bulk của việc khó-nhiều-token đi OpenCode free ($0) để không đốt quota Plus.

Nguồn:
- Coding Agent Index: <https://artificialanalysis.ai/agents/coding-agents>
- Astra vs Sol: <https://artificialanalysis.ai/models/comparisons/gpt-6-3-astra-vs-gpt-6-2-sol>
- ChatGPT Plus limits: <https://learn.chatgpt.com/docs/pricing>

## 5. Luồng vận hành hằng ngày

1. **Bạn giao việc cho thread chính (Dispatcher)** — mục tiêu, plan/spec nếu có, tiêu chí xong.
2. **Dispatcher:**
   - Câu hỏi, tóm tắt, kế hoạch → tự làm.
   - Feature/plan lớn → spawn **Lead** (`codex/gpt-6.3-astra` high) viết SPEC + chia task (mỗi task 6 mục brief). Human OK spec (hoặc plan đã duyệt) rồi mới build.
   - Từ task list của Lead: **mỗi task launch 1 builder thread riêng** với worktree riêng + brief (kèm token class/difficulty/quota):
     - Task khó + ít token → **Builder A** `codex/gpt-6.2-sol` `xhigh` (tuần tự với Lead).
     - Task nhiều token/dễ/bulk/song song → **Builder B** `opencode/muse-ember-1.1-free` `high` (mặc định).
     - Task khó + nhiều token → **Builder B first pass** thu hẹp, rồi lát cắt khó mới lên `codex/gpt-6.2-sol` `xhigh` nếu cần.
     - Builder yếu ở điểm khó → escalate **lát cắt khó đó** sang `codex/gpt-6.2-sol` `xhigh` bằng brief nhỏ, ít token, khi slot Codex trống.
   - Mỗi diff xong → gửi **reviewer khác family/model**:
     - Diff Sol (Codex) → **DeepSeek** `max` (OpenCode), read-only, tối đa 3 vòng.
     - Diff Builder B (Muse Ember) → **Lead Astra** playtest/acceptance.
   - **Lead Astra nghiệm thu cuối** mọi diff trước khi báo bạn; task tạo PR/branch riêng.
   - Docs → **Copywriter DeepSeek** `max` (fallback Muse Ember `high`).
   - Checks → **Ops** `nemotron-3.5-lightning-free`, paste output.
3. **Bạn duyệt:** xem thread trong T3 Code; quyết định merge/push/PR. Không cần approve từng routine call vì worker chạy `full-access` trong worktree.

## 6. Câu lệnh mẫu cho Dispatcher

- `Chạy plan docs/superpowers/plans/2026-12-17-01-policy-sandbox-text.md đi.`
- `Cho Lead viết SPEC và chia task trước, chưa spawn builder.`
- `Spawn 1 builder Sol xhigh làm task A1, worktree riêng, brief 6 mục.`
- `Spawn thêm 1 builder Muse Ember làm task A2 song song, worktree riêng.`
- `Task A2 Muse Ember yếu ở điểm khó, escalate lát cắt khó đó lên Sol xhigh đi (phần bulk để lại OpenCode).`
- `Gửi diff Sol này cho DeepSeek max review read-only; diff Builder B thì để Lead Astra playtest.`
- `Dừng thread Lead vừa tạo.` / `Dừng hết các thread đang chạy.`
- `Kiểm tra disk/RAM giúp t.` (ops, model free)
- `Viết README/changelog cho …` (copywriter DeepSeek)

## 7. Brief chuẩn

```
Task ID / title:
Goal:
Files in scope:
Files out of scope:
Done-when: <lệnh chạy phải pass + output paste nguyên văn>
Budget: <1 thread / thời gian / phạm vi>
Token class: ít/nhiều — Difficulty: dễ/khó — Quota: GPT (chỉ khi ít token) / OpenCode free (+ lý do nếu giao GPT)
Who reviews: <reviewer khác family/model + Lead acceptance>
```

Một task = một brief = một thread. Không nhồi nhiều task vào một thread.

## 8. Tự thao tác trong T3 Code UI

- **Tạo thread mới** trong project `Mehhcode` (`D:\Mehhcode`): chọn model theo bảng mục 2, `runtimeMode: full-access` cho worker (scope giới hạn trong worktree/task).
- **Worktree:** mỗi task chọn worktree mới → file sửa cô lập, 1 PR/branch/task; bạn tự merge/push.
- **Đổi model giữa chừng:** model picker trong thread, hoặc Dispatcher gọi `t3_thread_configure`.
- **Duyệt việc nhạy cảm:** merge/push/delete/rewrite history/migrations/deploy/spend → hỏi bạn.

## 9. Quy tắc duyệt & an toàn

- Worker threads chạy `full-access` để không dừng ở routine calls.
- Migrations, deploys, xoá file, rewrite history, tiền/quota, merge/push: **luôn hỏi bạn**.
- Không push / mở PR / merge nếu bạn chưa duyệt.
- Không assign Antigravity/Gemini, Claude/Grok/Muse/Pi/Kiro/fx.
- Không sửa file ngoài scope; không đụng file untracked của session khác.
- Máy yếu: 8 GB RAM → tối đa 2 thread nặng cùng lúc; build dùng `--target-dir "$env:TEMP\<dir>"` rồi xoá; không build full-workspace, không `--release`; không sửa `Cargo.toml` khi chưa duyệt.
- Shell: ưu tiên MCP `fastsh`; PowerShell chỉ cho query process/RAM/disk.

## 10. Xử lý sự cố

| Tình huống | Cách làm |
|---|---|
| ChatGPT Plus sắp hết quota | Dừng/không spawn Codex mới; xem `Settings > Usage`; OpenCode free chạy tiếp, diff queue chờ Lead nghiệm thu khi reset hoặc human duyệt |
| OpenCode free model lỗi/hết | Dừng role dùng model đó; chỉ đẩy critical path sang Codex tuần tự nếu ChatGPT còn dư, không thì chờ reset |
| Sol builder fail/yếu | Escalate Sol `xhigh` lại bằng brief nhỏ hơn khi slot Codex trống (vẫn 1 Codex/lần), không mở Codex song song |
| GPT thread phình token vào bulk | Dừng thread GPT đó; chuyển bulk sang OpenCode, chỉ giao lại lát cắt quyết định/khó đã khoanh vùng cho GPT |
| Provider crash (vd exit `3221225477`) | Retry đúng 1 lần cùng model; vẫn fail thì fallback model còn khả dụng hoặc báo human |
| Provider filter chặn cybersecurity | Viết lại brief trung tính hoặc route task sang Builder B (OpenCode); không lặp lại cùng provider đã chặn |
| Reviewer DeepSeek trả kết quả yếu | Gửi lại kèm diff package rõ hơn (tối đa 3 vòng); vẫn yếu thì Lead Astra tự playtest kỹ hơn ở bước nghiệm thu và/hoặc báo human |
| Thread stuck > 20 phút | Dừng, re-brief nhỏ hơn, relaunch |
| 2 thread sửa cùng file | Thread sau chờ thread trước merge |
| Muốn chắc không có gì tự chạy | Nói Dispatcher "dừng hết thread đang chạy" |
| Model không có trong picker | Provider tương ứng đang tắt/không có → xem bảng mục 1; Antigravity không nằm trong team nữa |
