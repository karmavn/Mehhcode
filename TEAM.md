# TEAM.md

Multi-agent team for `D:\Mehhcode` in T3 Code. File này tái tạo lại setup team.

> Cập nhật 2026-12-18: Antigravity đã hết gói Pro nên **không còn dùng Antigravity/Gemini trong team nữa**. Team chỉ chạy trên **ChatGPT Plus (Codex)** + **OpenCode free**. Mọi vai trò trước đây gánh bởi Antigravity (Builder B, Reviewer diff Codex, Copywriter, Escalation) đã chuyển sang OpenCode free, trừ Escalation lấy Builder A Sol `xhigh` chạy tuần tự bằng quota ChatGPT Plus.

## Machine

- `DESKTOP-FCLCS0H` — Windows x64, 8 cores, 8 GB RAM, ~88 GB free on `D:`.
- Single environment, no linked environments, no remote bot / phone approvals.
- MCP: `fastsh` (preferred for shell work). PowerShell only for process / RAM / disk queries.
- Temporary build dirs go under `$env:TEMP\<dir>` and are removed after use.
- Keep at most 2 heavy threads running at once (1 Codex + 1 OpenCode Builder B max).

## Nguyên tắc vận hành

1. **Một task = một thread = một worktree = một PR/branch.** Không nhồi nhiều task vào một brief/thread.
2. **Dispatcher không viết code.** Chỉ triage, viết brief, follow-up, tổng hợp báo cáo.
3. **Lead viết SPEC và chia task** (mỗi task một brief 6 mục), sau đó **duyệt/nghiệm thu cuối** mọi diff trước khi tới human.
4. **Reviewer phải khác model family với builder** (trong giới hạn chỉ còn Plus + OpenCode free):
   - Diff do **Codex (Sol)** build → **OpenCode DeepSeek** review read-only trước, rồi **Lead Astra** nghiệm thu/playtest cuối.
   - Diff do **OpenCode (Muse Ember Builder B)** build → **Lead Astra** playtest/acceptance trực tiếp (khác family, không mở thêm thread Codex reviewer).
5. **Tests pass trong worktree của thread; paste nguyên output, không tóm tắt.**
6. **Routine calls tự chạy** (`full-access` trong worktree). Chỉ dừng hỏi human cho: spend, merge/push/delete/rewrite history/migrations/deploy, hoặc ambiguity làm đổi goal.
7. **Token routing — GPT chỉ cho việc ít token:** Mặc định việc **nhiều token / dễ / lặp / dài** (bulk code, exploration, docs, ops, chạy test hàng loạt) → OpenCode free. **ChatGPT Plus (GPT) chỉ gánh việc ít token nhưng giá trị quyết định cao** (SPEC/chia task, nghiệm thu cuối, root-cause khó hẹp, lát cắt khó đã khoanh vùng). Việc vừa nhiều token vừa khó: OpenCode làm first pass để thu thập context và thu hẹp phạm vi trước, GPT chỉ xử lý điểm khó/quyết định, phần bulk còn lại quay về OpenCode — không ném cả task lớn vào GPT ngay từ đầu.

## Model roster

| Vai trò | Nền tảng/quota | instanceId | Model | Options | runtimeMode | Ghi chú |
|---|---|---|---|---|---|---|
| Dispatcher | OpenCode free | `opencode` | `opencode/deepseek-v4.1-flash-free` | `variant: "max"` | `full-access` | Thread chính. Triage, viết brief, follow-up, báo cáo. **Không code/không review.** |
| Ops / checks | OpenCode free | `opencode` | `opencode/nemotron-3.5-lightning-free` | — | `full-access` | Disk/RAM/test/deps. Một thread/lần; paste output. |
| Lead | **ChatGPT Plus** | `codex` | `gpt-6.3-astra` | `reasoningEffort: "high"` | `full-access` | Chỉ deciding tokens: viết SPEC, chia task 1-thread, playtest diff Builder B, nghiệm thu cuối mọi diff. **Chỉ 1 thread Lead.** |
| Builder A (task khó, ít token) | **ChatGPT Plus** | `codex` | `gpt-6.2-sol` | `reasoningEffort: "xhigh"` | `full-access` | Logic khó/security/parser/architecture nhưng scope hẹp, ít token. Worktree riêng, 1 task/thread/PR. **Tối đa 1 Sol builder.** Task khó mà nhiều token → Builder B first pass thu hẹp trước (xem Routing). |
| Builder B (task thường/nhiều token/song song) | OpenCode free | `opencode` | `opencode/muse-ember-1.1-free` | `variant: "high"` | `full-access` | Mặc định gánh việc nhiều token, dễ/lặp/bulk, hoặc song song với 1 Codex. Worktree riêng, 1 task/thread/PR. Yếu ở điểm khó → escalate lát cắt đó cho Sol `xhigh` (tuần tự, mục Escalation). |
| Reviewer (diff Codex) | OpenCode free | `opencode` | `opencode/deepseek-v4.1-flash-free` | `variant: "max"` | `full-access` (read-only) | Chỉ review diff do Codex Sol build; tối đa 3 vòng; không edit. Khác model/family với Sol; Lead Astra nghiệm thu sau. |
| Playtester/Reviewer (diff Builder B) | **ChatGPT Plus** (dùng thread Lead) | `codex` | `gpt-6.3-astra` | `reasoningEffort: "high"` | `full-access` | Lead Astra playtest/acceptance diff do Muse Ember (Builder B) build — khác family, không mở thread Codex riêng. |
| Copywriter | OpenCode free | `opencode` | `opencode/deepseek-v4.1-flash-free` | `variant: "max"` | `full-access` | Docs, README, PR text, changelog. Fallback: Muse Ember `high`. Không dùng ChatGPT. |
| Escalation builder | **ChatGPT Plus** (tuần tự) | `codex` | `gpt-6.2-sol` | `reasoningEffort: "xhigh"` | `full-access` | Builder B yếu ở điểm khó hoặc Sol làm yếu → Sol `xhigh` chỉ xử lý lát cắt khó đã khoanh vùng bằng brief nhỏ, ít token, khi slot Codex trống; phần bulk còn lại quay về OpenCode; diff sau đó do DeepSeek review + Lead Astra nghiệm thu. |

Không dùng: **Antigravity/Gemini mọi model** (hết Pro từ 2026-12-18 — kể cả `gemini-4-hydrogen` còn hiện trong picker, team không assign), Claude (`claude-opus-5-5`, `claude-sonnet-5-5` qua mọi provider), Grok, Muse/Pi/Kiro/fx.

Fallbacks:
- ChatGPT Plus hết/lụt quota → tạm dừng mọi thread Codex mới (Lead, Builder A, Escalation). Chỉ OpenCode free chạy tiếp (Dispatcher, Ops, Builder B, Reviewer, Copywriter); diff hoàn thành **queue chờ Lead Astra nghiệm thu** khi quota reset hoặc để human duyệt trực tiếp. Task security-critical nên chờ reset hoặc human duyệt — không tự coi là đã nghiệm thu.
- OpenCode free lỗi/hết → dừng Builder B/Reviewer/Copywriter; chỉ đẩy critical path sang Codex tuần tự (`gpt-6.2-sol` `xhigh` / `gpt-6.3-astra` `high`, vẫn 1 Codex/lần) nếu ChatGPT còn dư; không thì chờ reset.

## Chia quota ChatGPT Plus vs OpenCode free

ChatGPT Plus **dùng chung allowance giữa ChatGPT và Codex** (ước tính 5h: Astra 18–150 local messages, Sol 17–180; kiểm tra `Settings > Usage`).

- **Codex/ChatGPT Plus chỉ gánh việc ít token, giá trị quyết định cao:** Lead Astra `high` (SPEC/chia task/nghiệm thu/playtest) + Builder A/Escalation Sol `xhigh` cho lát cắt khó hẹp, chạy **tuần tự**. Playtester diff Builder B dùng chung thread Lead (không mở thread Codex mới).
- **OpenCode free gánh phần còn lại — việc nhiều token/dễ/bulk:** Dispatcher (`deepseek-v4.1-flash-free` `max`), Ops (`nemotron-3.5-lightning-free`), Builder B (`muse-ember-1.1-free` `high`), Reviewer first-pass diff Codex (`deepseek-v4.1-flash-free` `max`, read-only), Copywriter (`deepseek-v4.1-flash-free` `max`).

Token routing theo loại việc:

| Loại việc | Nền tảng gánh |
|---|---|
| Ít token, quyết định (SPEC/chia task/acceptance/verdict) | GPT — Lead Astra `high` |
| Ít token, khó hẹp (logic/security/parser scope nhỏ) | GPT — Builder A Sol `xhigh` |
| Nhiều token / dễ / lặp / bulk / dài (code hàng loạt, exploration, docs, ops, test) | OpenCode free (Builder B/Dispatcher/Ops/Copywriter) |
| Nhiều token + khó | OpenCode first pass thu hẹp → GPT lát cắt khó → OpenCode phần bulk còn lại |

Hard guards:
1. Chỉ **1 thread Codex Astra** (Lead). Không có Astra builder/reviewer thread riêng.
2. Tối đa **1 Sol builder** cùng lúc; không có Sol thứ hai song song.
3. **Không chạy 2 thread Codex cùng lúc** (Astra + Sol) — luôn tuần tự, kể cả khi Lead cần nghiệm thu gấp: nghiệm thu/Builder chờ lượt nhau. (Ngoại lệ duy nhất: human xác nhận usage dashboard còn room tường minh cho lần đó.)
4. Reviewer khác family/model với builder: diff Sol → DeepSeek (OpenCode) review; diff Muse Ember (Builder B) → Lead Astra playtest/acceptance. Không để cùng model vừa build vừa là reviewer độc nhất.
5. Builder yếu → escalate **Sol `xhigh`** (`codex/gpt-6.2-sol`) bằng brief nhỏ hơn, chạy tuần tự khi slot Codex trống; không mở thêm Codex song song, không mặc định `max`.
6. Copywriter = DeepSeek Flash `max` trên OpenCode free (fallback Muse Ember `high`); không dùng ChatGPT.
7. Không dùng `max`/`persistent` mặc định cho Codex; Lead chỉ `high`, Sol chỉ `xhigh`.
8. Máy 8 GB RAM: tối đa 2 thread nặng cùng lúc (1 Codex + Builder B); nếu 2 builder đang chạy thì queue review/acceptance/copywriter sau.
9. Mọi worker chạy `full-access` nhưng scope giới hạn trong worktree của task; cấm sửa `Cargo.toml` khi chưa duyệt, cấm `--release`/full-workspace build.
10. **Token guard cho GPT:** mọi brief giao GPT (Lead/Builder A/Escalation) bắt buộc ghi token class = ít + scope hẹp cụ thể. Thread GPT phình scope (thêm nhiều file/message ngoài brief, sa vào bulk work) → dừng, chuyển phần bulk sang OpenCode, GPT chỉ giữ lại điểm quyết định/điểm khó. Không giao việc nhiều token/dễ cho GPT chỉ vì "cho chắc".

## Routing

- **New feature / plan mới** → spawn **Lead Astra high** viết `SPEC.md` + chia task (mỗi task 6 mục dưới đây). Human OK spec (hoặc đã có plan được duyệt) rồi mới build.
- **Task khó + ít token** (logic/security/parser/architecture scope hẹp) → **Builder A Sol xhigh**, 1 thread riêng + worktree riêng.
- **Task nhiều token / dễ / bulk / song song** → **Builder B Muse Ember `high`** (OpenCode), 1 thread riêng + worktree riêng. Đây là mặc định.
- **Task khó + nhiều token** → **Builder B (OpenCode) first pass** thu thập context, làm phần bulk và khoanh vùng điểm khó; phần khó đã khoanh mới giao **Sol xhigh** (ít token) nếu cần; phần bulk còn lại quay về OpenCode.
- **Mỗi task một thread riêng:** Dispatcher lấy task list từ Lead, viết đúng 1 brief/task, launch 1 builder thread/task; không gộp nhiều task vào 1 thread.
- **Code, tests, refactors** → builders theo token routing trên; builder yếu ở điểm khó → escalate **lát cắt khó đó** cho **Sol `xhigh`** (`codex/gpt-6.2-sol`) tuần tự bằng brief nhỏ, ít token — không escalate cả cục bulk.
- **Mọi diff** → review read-only khác family/model theo bảng roster (Codex-built → DeepSeek OpenCode; OpenCode-built → Lead Astra), tối đa 3 vòng → **Lead Astra nghiệm thu** trước khi tới human.
- **Docs, README, PR text, changelog** → Copywriter **DeepSeek Flash `max`** (fallback Muse Ember `high`).
- **Checks** (disk/RAM/tests/deps) → **Ops thread** `nemotron-3.5-lightning-free`, một thread/lần, paste output nguyên văn.
- **Questions, summaries, plans** → Dispatcher.
- **PR/merge/push** → cần human duyệt. Mỗi task một PR/branch theo scope; không tự merge.

## Brief format (Dispatcher viết cho mỗi thread)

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

Quy tắc brief: một task = một brief = một thread; nếu brief chưa rõ, Dispatcher ghi quyết định một dòng vào `DECISIONS.md` (nếu có) hoặc ledger và hỏi Lead làm rõ, không tự ý gộp task.

## Approvals / An toàn

- Worker threads (Builder/Reviewer/Lead/Copywriter/Ops) chạy `full-access` để tự chạy routine calls không cần approval từng bước.
- Chỉ dừng hỏi human: spend, merge/push, xoá file, rewrite history, migration/deploy, hoặc ambiguity làm đổi goal.
- Không sửa file ngoài scope; không đụng file untracked của session khác.
- Không push / mở PR / merge khi human chưa duyệt.
- Không assign Antigravity/Gemini, Claude (`claude-opus-5-5`, `claude-sonnet-5-5`), Grok, Claude provider, Muse/Pi/Kiro/fx.
- Khi plan đã được duyệt, Dispatcher tự launch Lead/builders/reviewers/ops theo routing trên mà không xin approval từng thread; dừng khi plan xong hoặc blocked.

## Verification

- Tests pass trong worktree của thread; **paste nguyên output**, không chỉ tóm tắt số pass.
- Reviewer khác family/model verdict trên mọi diff (max 3 vòng); Lead Astra verdict/nghiệm thu cuối trước khi báo human.
- Acceptance tối thiểu cho code: tests + clippy của crate bị đổi, guardrails liên quan, worktree clean.
- Báo cáo cuối: **done / waiting on you / failed / cost**.

## Model economics (Artificial Analysis, accessed 2026-12-17)

Chỉ giữ các model còn dùng sau khi bỏ Antigravity (2026-12-18). Số Gemini/Antigravity cũ đã gỡ khỏi bảng active — không còn là lựa chọn.

| Model + effort | Intelligence Index | Cost / task | FrontierCode 2.0 | Terminal-Bench 4.1 | Engineering | Use |
|---|---|---|---|---|---|---|
| GPT-6.3 Astra `high` | 61 | $1.95 | 45.0% | 64.1% | 65 | Lead (ChatGPT Plus, 1 thread) + playtest diff Builder B |
| GPT-6.3 Astra `xhigh` | 62 | $2.74 | 44.6% | 66.7% | 66 | Chỉ khi fallback khó; tốn Codex quota |
| GPT-6.3 Astra `max` | 64 | $6.13 | 48.4% | 66.2% | 68 | Chỉ khi xhigh fail |
| GPT-6.3 Astra `persistent` | 63 | $18.53 | 48.1% | 63.6% | 67 | Tránh |
| GPT-6.2 Sol `high` | 55 | $0.56 | 40.2% | 58.1% | 59 | Fallback rẻ |
| GPT-6.2 Sol `xhigh` | 56 | $0.65 | 42.8% | 55.1% | 60 | Builder A / Escalation (ChatGPT Plus, 1 slot, tuần tự) |
| GPT-6.2 Sol `max` | 57 | $1.01 | 44.4% | 60.1% | 61 | Không dùng cho agentic code |
| OpenCode free (`deepseek-v4.1-flash-free` `max`, `muse-ember-1.1-free` `high`, `nemotron-3.5-lightning-free`) | — | $0 (free tier) | — | — | — | Dispatcher, Ops, Builder B, Reviewer diff Codex, Copywriter |

Coding Agent Index (agent harness, AA v2.1, median 49):

| Setup | Index | Cost / task | Time / task |
|---|---|---|---|
| Codex · GPT-6.3 Astra `max` | 55 | $6.20 | 22.7 min |
| Codex · GPT-6.2 Sol `xhigh` | 49.8 | $0.90 | — |
| Codex · GPT-6.1 Terra | 48.6 | $1.53 | — |

Notes:
- AA costs are pay-per-token API references, not subscription bills. On ChatGPT Plus the real budget is shared usage (Settings > Usage); on OpenCode free the budget is the free-model availability. Đó là lý do Codex giới hạn ở Lead + Builder A/Escalation tuần tự, còn Builder B/review/copywriter chạy OpenCode free.

## Failure modes

- ChatGPT Plus usage limit hit: pause new Codex threads (Lead/Builder A/Escalation); OpenCode free chạy tiếp (Builder B/Reviewer/Copywriter); diff queue chờ Lead Astra nghiệm thu khi reset hoặc human duyệt trực tiếp; security-critical chờ reset/human.
- OpenCode free model lỗi/hết: dừng Builder B/Reviewer/Copywriter dùng model đó; chỉ đẩy critical path sang Codex tuần tự (`gpt-6.2-sol` `xhigh` / `gpt-6.3-astra` `high`) nếu ChatGPT còn dư; không thì chờ reset.
- Provider crash/exit code lạ (vd `3221225477`): retry đúng 1 lần với cùng model; nếu vẫn fail thì fallback sang model còn khả dụng hoặc báo human.
- Provider filter chặn nội dung cybersecurity: viết lại brief trung tính (tên hàm/file + mô tả logic), hoặc chuyển task sang Builder B (OpenCode) thay vì lặp lại cùng provider đã chặn.
- GPT thread phình token (scope nở ngoài brief ít token): dừng thread GPT đó, chuyển bulk sang OpenCode, chỉ giao lại lát cắt quyết định/khó đã khoanh vùng.
- Thread stuck 20 min: stop, re-brief smaller, relaunch.
- Same file touched twice: second thread waits for the first merge.
- Machine offline: the whole fleet stops; nothing is remote.
- Claude quota: never assign `claude-opus-5-5` / `claude-sonnet-5-5`.
- Antigravity: never assign (hết Pro 2026-12-18).

## Launch snippets

Lead (top-level thread — the only Codex Astra role; full-access):

```js
t3_thread_launch({
  projectId,
  title,
  message, // brief: SPEC + task split / final acceptance
  modelSelection: { instanceId: "codex", model: "gpt-6.3-astra", options: { reasoningEffort: "high" } },
  runtimeMode: "full-access",
  notifyOnCompletion: true,
})
```

Builder A (top-level thread, own worktree, Codex Sol xhigh — max 1 at a time, tuần tự với Lead — 1 task/thread):

```js
t3_thread_launch({
  projectId,
  title,
  message, // full 6-field brief, exactly one task
  modelSelection: { instanceId: "codex", model: "gpt-6.2-sol", options: { reasoningEffort: "xhigh" } },
  workspaceStrategy: { type: "worktree" },
  runtimeMode: "full-access",
  notifyOnCompletion: true,
})
```

Builder B (top-level thread, own worktree, OpenCode Muse Ember — max 1 at a time — 1 task/thread):

```js
t3_thread_launch({
  projectId,
  title,
  message, // full 6-field brief, exactly one task
  modelSelection: { instanceId: "opencode", model: "opencode/muse-ember-1.1-free", options: { variant: "high" } },
  workspaceStrategy: { type: "worktree" },
  runtimeMode: "full-access",
  notifyOnCompletion: true,
})
```

Escalation builder (khi Builder B/Sol yếu — Sol xhigh làm lại bằng brief nhỏ hơn, chạy tuần tự khi slot Codex trống):

```js
t3_thread_launch({
  projectId,
  title,
  message, // brief thu nhỏ + link to failed diff/thread
  modelSelection: { instanceId: "codex", model: "gpt-6.2-sol", options: { reasoningEffort: "xhigh" } },
  workspaceStrategy: { type: "worktree" },
  runtimeMode: "full-access",
  notifyOnCompletion: true,
})
```

Copywriter (OpenCode free quota):

```js
t3_thread_launch({
  projectId,
  title,
  message,
  modelSelection: { instanceId: "opencode", model: "opencode/deepseek-v4.1-flash-free", options: { variant: "max" } },
  runtimeMode: "full-access",
  notifyOnCompletion: true,
})
```

Reviewer diff Codex (child thread, read-only, OpenCode DeepSeek):

```js
delegate_task({
  role: "review",
  task, // read-only brief + diff package; verdict per finding
  target: { providerInstanceId: "opencode", model: "opencode/deepseek-v4.1-flash-free", options: { variant: "max" } },
  runtimeMode: "full-access",
  isolation: "shared",
  mode: "async",
})
```

Ghi chú: diff do OpenCode Builder B build không gửi lại cho chính Muse Ember review đơn độc — **Lead Astra** playtest/acceptance (khác family) và nghiệm thu cuối. Khi cần re-review scoped sau fix wave, reviewer chọn model khác với builder đã fix.

Switch Dispatcher model:

```js
t3_thread_configure({
  modelSelection: { instanceId: "opencode", model: "opencode/deepseek-v4.1-flash-free", options: { variant: "max" } },
})
```
