# 测试基线（apps/web · vitest）

> 状态：2026-11-29，基线 `4a700d6`（main）。维护人：Quinn（测试）。
> 用途：任何 PR 的 web 检查红/绿，先对照本文件判「**回归**」还是「**基线本来就红**」。
> 判红只看**新增**的失败用例名；基线内已有的失败不算 PR 的责任，但别让它变多。

## 0. 现状

- `apps/web` 的 `pnpm test`（`vitest run`）**此前跑不起来**：仓库没有 `vitest.config.ts`，
  vitest 用默认 node 环境、不加载 `src/test/setup.ts`，带 DOM 的用例一导入就
  `ReferenceError: window is not defined`。`tsconfig.node.json` 里一直列着 `vitest.config.ts`，
  说明它是搬迁时漏掉的，不是有意不跑。
- 本次补上配置（双 project：`jsdom` vmThreads + `forks`），并修掉一批**机械类**失败。
- 剩下的红分三类，见 §3；其中 **A 类要产品/后端口径决定**，不是改测试能解决的。

## 1. 怎么跑

```bash
cd apps/web
pnpm install --frozen-lockfile     # 必须是真实安装，不要把 node_modules 软链到别的 worktree
pnpm test                          # = vitest run，配置见 apps/web/vitest.config.ts
pnpm test -- --testTimeout=60000   # 机器上有别的重活时，用它区分「真失败」和「被负载拖超时」
```

环境前提：

- Node 22 / pnpm 12.6，`--frozen-lockfile`；依赖半装状态会让整轮退化成
  `Cannot read properties of null (reading 'useMemoCache')` / `Invalid hook call` 这类假失败。
- 配置里钉了 `TZ=America/Los_Angeles`（本地日边界用例，UTC 机器上会假绿/假红）。
- 默认 `testTimeout` 是 5s（与上游 CI 相同）。本机同时跑 7 个 Bot 的 Rust 构建时，
  `userEvent` 类用例会成片超时——**那不是回归**，先 `--testTimeout=60000` 复验再判。

## 2. 已验证的通过批次（2026-11-29，宽松超时）

| 目录 | 用例 | 结果 |
|---|---|---|
| `src/components` | 616 | 全绿 |
| `src/hooks` | 396 | 全绿 |
| `src/pages/Automations` | 365 | 全绿 |
| `src/pages/Apps` | 13 | 全绿 |
| `src/api` | 63 | 全绿 |
| `src/contexts` | 18 | 全绿 |
| `src/types` | 25 | 全绿 |
| `src/utils` | 10 | 全绿 |
| `src/plugins` | 6 | 全绿 |

`src/pages` 其余页面在负载 40+ 的机器上未能跑完一轮完整基线（进程被重启打断），
所以**没有全量数字**；按目录复跑即可（见 §5）。

## 3. 当前红（分类）

### A 类：契约漂移——测试按 dsalpha 的 Python 后端写的，roostbot 的 Rust API 没有这些形状

| 用例 | 数量 | 依据 |
|---|---|---|
| `useChatMessages.autoRetry.test.ts` | 21 | 客户端打 `POST /threads/{id}/retry` 并等 `event: retry` + `recovery` 字段；**Rust 端既无 `/retry` 路由，也无 `retry` 帧**（`grep -rn '"retry"' crates/` 只命中无关的备份扫描），测试里真实 transport 收到 404 |
| `sendChatMessageStream: per-turn tuning / subagents / steer_only`（`api.test.ts`） | 5 | Rust 的 `SendBody` 只有 `message/model/mode/attachments`；客户端有意不发 `fast_mode` / `subagents_allowed` / `reasoning_effort`（`utils/api/messages.ts` 有注释），`steer_only` 已改名 `mode: "steer"` |
| `replayThreadHistory: the page request`（`api.test.ts`） | 3 | 客户端改走 `GET /threads/{id}/messages?limit&before`，测试还断言旧的 `/messages/replay?before_turn` |

> 这三组都是**产品口径**问题：是补后端（retry + tuning 字段），还是删掉前端死路径和它们的测试。
> 见 §4 的待决项。

### B 类：断言 / mock 过期（已在本次修复）

| 用例 | 数量 | 修法 |
|---|---|---|
| `ActivityBlock.failed / ActivityBlock.lifecycle / MessageList.lifecycle / MessageList.modelFallback / MessageList.chartAnnotation / refusedDirectTool` | 28 | 这些文件用「手抄的对象字面量」mock `charts/InlineArtifactCards`，组件新增 `cardArtifactOf` / `openCardTarget` 后 mock 就缺导出。改成 `async (importOriginal) => ({ ...(await importOriginal()), …overrides })` |
| `src/__tests__/e2eImportGraph.test.ts` | 1 | 它只扫 `e2e/*.spec.js` 顶层，而本仓 e2e 只有 `e2e/perf/*.spec.js`，于是 `specs.length` 为 0。改成递归收集 |
| `src/lib/bars/__tests__/currencyDisplay.test.ts` | 1 | `minMove: 10 ** -4` 是 `0.00009999999999999999` 而不是 `0.0001`；改成按小数位解析 `Number(\`1e-${places}\`)` |
| `src/locales/__tests__/keys.test.ts` | 1 | `zh-CN` 把 `toolArtifact.bot.role.chief_of_staff` 翻成了「幕僚长」，违反「Agent / Chief of Staff 不译」的house rule；改为 `Chief of Staff` |
| `src/styles/__tests__/tokenRefs.test.ts` | 1 | `ReviewPanel.tsx` 三处用了未声明的 `--color-bg-base`；按背景角色表改为字段用的 `--color-bg-input` |

### C 类：待复验（在负载机器上观察到，尚未在安静环境逐个定性）

`replayHistory.leftOnScreen` 5 · `FilePanel.emptyTab` 3 · `ComputersDialog.remoteControl` 1 ·
`Orders.page` 1 · `BotsPanel` 1。多数像超时（`userEvent` + 默认 5s），但没有复验前不要当结论。

## 4. 待决（挡住把 `pnpm test` 提成必需检查）

1. **retry 协议**：后端补 `/retry` + `retry` 帧，还是删掉前端 `session/stream/autoRetry.ts` 与它的 24 个用例？
2. **per-turn tuning**：发送体的 `fast_mode` / `subagents_allowed` / `reasoning_effort` 后端要不要实现？
   现在 UI 上有开关、发送时被丢掉（`utils/api/messages.ts` 注释：*"they are the old backend's.
   Dropped until ours has them"*）——用户翻开关没有效果，这是产品缺口，不是测试问题。
3. `docs/design/web-adaptation-todo.md` §7 的「5 个过期断言测试」里，`api.stop.test.ts` 已随实现收敛；
   `api.test.ts` 的 4 个 replay 断言与 3 个 tuning 断言仍在此列。

这三项定了，基线的 A 类一次清掉，`ci.yml` 的 `web` job 才能把 `pnpm test` 取消注释并设为必需。

## 5. 复跑与判红

```bash
# 只跑已知红，逐个定性
pnpm test -- src/pages/ChatAgent/hooks/__tests__/useChatMessages.autoRetry.test.ts --testTimeout=60000

# 按目录跑（大目录拆开，避免一次跑太久被打断）
pnpm test -- src/pages/ChatAgent --testTimeout=60000
```

判定规则：

1. 失败用例名在 §3 → 「一直失败」，不拦 PR；失败**数量变多**要问新失败是谁的。
2. 不在 §3 → 「新增失败」，拦 PR，把用例名 + 报错贴到 PR 评论。
3. 一次红一次绿 → 「flaky」，记到 §3 C 类，并尽量改成确定性用例（不 `skip`）。

## 6. 后端（Rust）

`just ci` 在 main 上全绿（CI `rust (fmt / clippy / test)` 与 main 同步）。
后端不是这次的红灯来源；本文件只记录前端。
