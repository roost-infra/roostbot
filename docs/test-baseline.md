# 测试基线（apps/web · vitest）

> 状态：2026-11-29，**全绿**。基线：`main` @ `8e744df` + #82（`chore/vitest-and-adr`）。
> 维护人：Quinn（测试）。用途：任何 PR 的 web 检查红了，先对照本文件判「**回归**」还是
> 「环境/负载问题」；基线内没有已知失败，红就是回归。

## 0. 现状

- `apps/web` 的 `pnpm test`（`vitest run`）**全绿**：`1007` 个测试文件 / `11116` 条用例通过。
  配置在 `apps/web/vitest.config.ts`（双 project：`jsdom` vmThreads + `forks`），
  `src/test/setup.ts` 负责 i18n、jsdom shim 与 node 环境的浏览器陷阱。
- `ci.yml` 的 `web` job 已打开 `pnpm test`（顺序：typecheck → test → build），
  不再有「基线本来就红」的豁免。
- 本轮（#82 第二部分）清掉的是一批**契约漂移**和**未接完的前端桩**，不是靠 skip：
  retry / retry 帧、逐行审批作答、feature gate、文案与菜单断言、两段式发送/取消取流等，
  详见 §3。

## 1. 怎么跑

```bash
cd apps/web
pnpm install --frozen-lockfile     # 必须是真实安装，不要把 node_modules 软链到别的 worktree
pnpm test                          # = vitest run，配置见 apps/web/vitest.config.ts
pnpm test -- --testTimeout=60000   # 机器上有别的重活时，用它区分「真失败」和「被负载拖超时」
pnpm typecheck                     # tsc -b，CI 同款
```

环境前提：

- Node 22 / pnpm 12.6，`--frozen-lockfile`；依赖半装状态会让整轮退化成
  `Cannot read properties of null (reading 'useMemoCache')` / `Invalid hook call` 这类假失败。
- 配置里钉了 `TZ=America/Los_Angeles`（本地日边界用例，UTC 机器上会假绿/假红）。
- 默认 `testTimeout` 是 5s（与上游 CI 相同）。本机同时跑多个 Rust 构建时，
  `userEvent` 类用例会成片超时——**那不是回归**，先 `--testTimeout=60000` 复验再判。
- 一台空闲的 8 核机器上整轮约 2.5–3 分钟（2026-11-29 实测 163–173s，load≈3.5）。

## 2. 已验证的通过批次（2026-11-29）

| 范围 | 测试文件 | 用例 | 结果 |
|---|---|---|---|
| 全量 `pnpm test` | 1007 | 11116 | 全绿 |
| 其中 `forks` project（vm 池跑不了的 jsdom 用例） | 14 | — | 全绿 |

单目录复跑（大目录拆开，避免一次跑太久被打断）：

```bash
pnpm test -- src/pages/ChatAgent --testTimeout=60000
pnpm test -- src/pages/ChatAgent/utils/__tests__/api.stop.test.ts
```

## 3. 本轮修掉的失败（分类）

### A 类：契约漂移——测试还按旧后端形状写

| 用例 | 数量 | 处理 |
|---|---|---|
| `useChatMessages.autoRetry.test.ts` | 21 | 发送改为「POST 202 + `Content-Location` → GET events」、重试改为「POST /retry 202 → GET events」；`retry` 帧经 `projectFrame` 投影、`turn_completed` 后仍按建议重试（不再是「metadata 后重连」）；用例改为在 api 边界驱动前端事件，请求体断言按当前 body（`message` / `run_id`，无 `messages`/`subagents_allowed`/`request_key`） |
| `api.stop.test.ts` | 4 | `cancelWorkflow` 先读最新 turn 再 `POST /turns/{id}/interrupt`（5s 超时）；`sendChatMessageStream` 的 AbortError 用例补上 202+events 两段式取流 |
| `useChatMessages.toolApprovalResume.test.ts` | 4 | 工具审批已改为逐行 `POST /approvals/{id}/answer`：断言 `sendApprovalAnswer`，批内每张卡各自立即作答；refused 时卡回到 pending |
| `useChatMessages.orderApprovalResume.test.ts` | 1 | 同上：keyed order 也按自己的 approval id 逐行作答，不再发 `order_decisions` 旧批量体 |
| `useChatMessages.forkRefusal.test.ts` | 3 | 同上，改用 `sendApprovalAnswer`；逐行审批路径补了 `stale_fork` 恢复（重新加载线程 + `chat.forkStaleRegenerate`） |

### B 类：功能门禁 / 文案 / 菜单漂移（断言更新到当前产品）

| 用例 | 数量 | 处理 |
|---|---|---|
| `MarketView.mobileComposer` | 3 | Market 页现由 `useFeatureEnabled('market')` 门禁；测试把 feature 打开 |
| `pluginsRouteMount`（`?tab=brokerages`） | 1 | brokerages 段受 `useFeatureEnabled('brokerages')` 控制；测试把 feature 打开 |
| `Orders.page`（empty ledger） | 1 | 空账本的分支依赖 `useHasConnectedBrokerage` → features 读；测试把 feature 打开 |
| `BotsPanel` | 1 | 「v1 不强制审批 / 不限制记忆范围」的旧说明已换成当前 `bots.approvalNote.*` / `bots.memoryScopesNote` |
| `FilePanel.emptyTab` | 2 | 新标签菜单新增 `Code review`（有 thread 时提供）；断言补上 |
| `replayHistory.leftOnScreen` | 5 | 「隐藏开场」只认 `onboarding` 技能（空 query + 无附件）；带附件的回合是用户开的，会画 user 行。fixture 与断言按当前口径改 |

### C 类：导入/环境问题

| 用例 | 数量 | 处理 |
|---|---|---|
| `toolDisplayConfig.newTools` / `knowledgeRoomBot` | 2 个文件（0 test）| `@vitest-environment node` 下模块图经 `@/lib/bars` 拉到 `@/lib/supabase` → `@supabase/realtime-js` 在 import 期读 `window`；在测试里 mock 掉 `@/lib/supabase`（保留 node 环境） |
| `Markdown.blocks` | 1 个文件（0 test）| 它引 `e2e/perf/streamFixture.js`，后者依赖缺失的 `e2e/helpers/mockResponses.js`；把纯文案 `buildReply` 拆到 `e2e/perf/replyFixture.js`，测试只引纯 fixture（e2e 运行时缺件仍是 #123） |
| `ImageReply` | 2 | jsdom 的 `Response` 不能吃 jsdom `Blob`（`blob()` 要 Node stream）；测试改用只含 `ok` / `blob()` 的桩 |

## 4. 已定的口径

1. **retry（ADR 0023）**：`POST /threads/{id}/retry` 是 202 + `Content-Location`，客户端再订阅
   `GET /threads/{id}/events?run_id=…`；`retry` 帧（`auto_retry` / `retry_count` / `max_retries` /
   `recovery` / `run_id`）由 `projectFrame` 投影，客户端自行退避重试；`resend` 不在 SSE 上出现，
   只用于「连接在 run 之前就断了」的客户端本地判断（`DROPPED_BEFORE_RUN`）。
2. **per-turn tuning**：发送体没有 `fast_mode` / `subagents_allowed` / `reasoning_effort` /
   `request_key` 等字段（`api.test.ts` 断言「不发」）；后端补字段时那几条会提醒一起改。
3. **replayThreadHistory**：`GET /threads/{id}?limit&before`（seq 分页）；`beforeTurn` 保留在签名里但不上线。
4. **审批作答**：工具/订单审批逐行 `POST /approvals/{id}/answer`（卡片的 `approvalId` 就是
   approval item id），不再走 `hitl_response` 的批量体；`stale_fork` 时重新加载线程。
5. e2e：`pnpm test:e2e` 仍跑不了任何用例（没有 `playwright.config.js`、没有功能 spec，
   perf spec 还缺 `e2e/fixtures.js` / `e2e/helpers/*`）→ **#123**，不归本基线管。

**因此 `ci.yml` 的 `pnpm test` 已打开**；`web` job 仍不是「必需检查」的仓库设置项
（GitHub 分支保护在仓库设置里改，不在这个文件里）。

## 5. 判红

1. 先看是不是环境：依赖半装、负载过高、`node_modules` 软链 → 按 §1 复验。
2. 一次红一次绿 → 记成 flaky，尽量改成确定性用例（**不 skip**）。
3. 稳定红 → 回归，把失败用例名 + 报错贴到 PR；本文件没有「已知红」可对照了。

## 6. 后端（Rust）

`just ci`（fmt + clippy -D warnings + test）与 CI 的 `rust` job 同步。
本文件只记录前端；Rust 侧的 retry/审批契约见 `docs/adr/0023-thread-retry.md` 与
`docs/contracts/api-v1.md`。
