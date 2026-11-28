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

| 用例 | 数量 | 现状（2026-11-29 定口径后） |
|---|---|---|
| `useChatMessages.autoRetry.test.ts` | 21 | **仍红**。Rust 端既无 `POST /threads/{id}/retry` 也无 `event: retry` 帧，真实 transport 收到 404。口径：删前端死路径（Arch 决定），但该路径与 `useChatMessages.ts` 的 113 处引用、以及失败回复上的手动 Retry 共用代码，不是一次可安全摘除的孤立模块 → 交给前端在 #122 里做，做完一并删这 21 个用例 |
| `sendChatMessageStream: per-turn tuning / subagents`（`api.test.ts`） | 4 | **已改为断言「请求体没有这些字段」**，并在旁注指向 #122（后端补字段时这条会提醒一起改）。`steer_only` 改断言 `mode: "steer"` |
| `replayThreadHistory: the page request`（`api.test.ts`） | 3 | **已按新契约改**：`GET /threads/{id}?limit&before`（`beforeTurn` 保留在签名里但不上线，因客户端改为 seq 分页） |
| `artifact_comment_ids / reading / request_key / workspace_id`（`api.test.ts`） | 2 | **同上改为断言不存在**（`SendBody` 没有这些字段） |

> 结论：`api.test.ts` 89/89 已绿；**只剩 retry 那 21 个**等前端删死路径。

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
`Orders.page` 1 · `BotsPanel` 1 · `useChatMessages.forkRefusal` 3。多数像超时（`userEvent` + 默认 5s），
`forkRefusal` 那 3 个和 retry 是一套数据流，等 #122 一起处理。复验前不要当结论。

## 4. 已定的口径（2026-11-29，Arch）

1. **retry：删前端，不补后端。** `/retry` 与 `retry` 帧不存在；roostbot 的 turn/item 是历史真相（ADR 0013），
   「重跑」要新增 turn，先定语义 → **#122**（4 个待定设计点）。删代码这件事交给前端做（见上表：不是孤立模块）。
2. **per-turn tuning：不删客户端，只改断言。** 客户端本来就不发这几个字段；测试改成断言「不发」并指向 #122，
   后端哪天加了字段，这几条会立刻提醒要一起改。
3. `replayThreadHistory` 断言按新契约走（端点是有意换的）。
4. e2e：`pnpm test:e2e` 跑不了任何用例（没有 `playwright.config.js`、没有功能 spec）→ **#123**，不归本基线管。

**因此 `ci.yml` 的 `pnpm test` 暂时仍不打开**：等 #122 把 retry 死路径（含那 21 个用例）删掉，
再一次性打开并设为必需检查。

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
