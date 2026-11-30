# Harness 契约：只有一个，就是我们自己的 loop

> 决策见 ADR 0010（已改写）。**不引入 roost-cloud 的 RuntimeProvider / AgentAdapter 四层模型**，
> 也不做"每个线程选一个 harness"。
>
> 我们的 harness = `roostbot-agent` 的 loop + 中间件链 + 工具层。
> 外部 CLI（Claude Code / Codex / Grok / DSH）**不是并列的 runtime，而是 loop 调用的工具**。

---

## 1. 为什么不做多 runtime

引入 `AgentAdapter` 抽象的前提是"多个 harness 能力不同、要按线程选"。代价：

| 代价 | 具体 |
|---|---|
| 能力矩阵爆炸 | 4 个 harness × 6 个能力位，前端要按 capability 分支 |
| 协议客户端 | ACP 客户端 + Codex app-server 两套；ACP 的权限桥接还是坏的（roost-cloud 实测） |
| 事件归一化 | 每个 harness 一套私有事件，翻译成本高 |
| 审批不可控 | harness 自带审批，绕过我们的 `order_governance` |
| 用量归因 | 依赖 harness 上报（roost-cloud 实测未归一化） |

而这些代价换来的"多一个 harness 可选"，对我们**不是核心价值**——
产品价值在平台工具、交易审批、PTC 执行、上下文策略，这些只有自己的 loop 才管得住。

## 2. 我们的 harness 是什么

```text
Turn 进来
  │
  ├─ before_turn      提示词装配 / 运行时上下文 / 技能加载 / 工具面
  ├─ 循环（≤ max_steps）
  │    ├─ before_model   消息窗口裁剪 / 缓存断点 / thinking 绑定
  │    ├─ before_tool   重复调用守卫 / 审批中断 / 提问中断 / park
  │    ├─ 模型调用       经控制面代理（key 不进沙箱）
  │    ├─ after_model    steering / 审批中断
  │    ├─ 工具执行       ├─ 平台工具（行情、订单、制品、记忆）
  │    │                └─ 沙箱工具（bash / 写文件 / PTC 跑脚本）
  │    └─ after_tool     结果落库 / provenance（大结果逐出在工具出口，见 §2）
  └─ after_turn       压缩 / 计费 / outbox
```

这六个钩子就是"harness"的全部对外形状（内部实现见 `roostbot-agent`）。

**thinking 绑定**：开启扩展思考时，Anthropic 要求把上一轮 assistant 的
`thinking` 块连同签名原样带回（工具循环 / 审批续跑）。引擎把它放在
`Message::opaque`（不混进正文），适配器负责按协议回放；跨回合由
`ItemKind::ProviderOpaque` 持久化、`HistoryProjection` 挂回 assistant。
细则见 ADR 0041。

### 已经能跑的部分（loop 已落地）

| 能力 | 状态 | 落点 |
|---|---|---|
| 流式模型调用（增量 → `item_delta`） | ✅ | `Model::stream` + `Engine` 内回调 |
| 协作式取消（检查点退出 + 终态事件） | ✅ | `CancelFlag` / `Cancellation` |
| 工具超时（默认 120s） | ✅ | `Engine::with_tool_timeout` |
| 工具失败不终止回合 | ✅ | 失败作为 tool 消息回给模型 |
| 审批（执行前**中断**回合，作答后续跑） | ✅ | `builtin::ApprovalGate` + `before_tool` 钩子 → `Flow::Interrupt` |
| 重复调用守卫（同一工具同一参数连续 N 次拒绝） | ✅ | `hygiene::RepeatCallGuard`（`before_tool`）→ `Flow::Refuse`（调用级，回合继续） |
| 大结果逐出（超阈值落盘，上下文只留预览 + 路径 + 行数） | ✅ | `hygiene::LargeResultEvictor`，在引擎**唯一**工具出口 `execute_tool` 判定；实现在 `roostbot-api/src/tool_results.rs` |
| 中途提问（`ask_user` → 问题卡，回答后续跑） | ✅ | `hygiene::AskUserGate` 复用审批 interrupt/resume；作答走 `POST /threads/{id}/messages` 的 `hitl_response` |
| 用量累计与预算上限 | ✅ | `Usage::add` + `builtin::UsageBudget` |
| 系统提示词注入 | ✅ | `builtin::SystemPrompt` |
| 步骤上限 | ✅ | `Engine::max_steps` |

**还没有**：运行时上下文、工具面冻结（都在 `skeletons.md` 里排队）。

`Flow` 的四个终态之外，工具卫生引入了第五个值 `Flow::Refuse`：**调用级**失败，
（见 ADR 0030）——只有这一次调用被拒，本步其余调用照常执行，回合继续。

## 3. 外部 CLI 怎么用：当工具，不当 runtime

Claude Code / Codex / Grok / DSH 仍然可以出现在产品里，但形态变了：

| 旧设想（多 runtime） | 现在 |
|---|---|
| `Thread.runtime = "claude-code"`，由 Claude Code 接管整个回合 | 一个工具 `claude_code({ task, cwd })`，在沙箱里跑 `claude -p ... --output-format stream-json`，把输出翻译成 item |
| 每个 harness 一套会话与审批 | 会话与审批都在我们的 loop 里；CLI 只是"被调用方" |
| `GET /v1/runtimes` 暴露能力矩阵 | 不需要；工具能力由工具自己的 schema 描述 |

好处：

- **审批仍然在我们手里**：CLI 想跑危险命令，走的是它的工具调用 → 我们拦；
- **用量仍然在我们手里**：模型调用经控制面代理，token 记账不依赖 CLI 上报；
- **上下文策略仍然在我们手里**：CLI 的输出只是工具结果，进不进上下文由中间件决定。

代价：CLI 的"自主性"被削弱（它不能自己多轮），适合"给一个明确任务，拿结果"的场景——
这恰好是 `claude_code` 这个产品功能原本的定位。

## 3.5 与 Codex 的 loop 对照

Codex 的 loop 是**五层嵌套**（`codex-rs/core/src/session/` 下约 4 000 行）：

| 层 | 落点 | 职责 |
|---|---|---|
| 1. 提交循环 | `handlers.rs`（940 行） | Op 队列：用户输入、打断、审批应答的入口 |
| 2. 回合循环 | `turn.rs:227` | 排空待处理输入（steering）→ 建提示词 → 采样 → 判断还要不要继续 |
| 3. 采样重试循环 | `turn.rs:1154` | 可重试错误退避重试；`ContextWindowExceeded` / `UsageLimitReached` 单独处理 |
| 4. 工具调度闸门 | `tools/parallel.rs:100` | 每个调用一个 task；`supports_parallel` 拿读锁并发，否则写锁串行 |
| 5. 单工具执行 | `tools/router.rs` | 真正跑工具，带取消与终态标记 |

几个值得注意的判定：

- **继续条件**：`needs_follow_up = model_needs_follow_up || has_pending_input`（`turn.rs:322`）——
  用户中途插话也算"继续"，不打断当前回合；
- **滚动压缩**：`should_roll_over = needs_follow_up && (请求新窗口 || token 到顶)`（`:342`），
  满足就在回合内压缩（`:355`），而不是等下一个回合；
- **重试**：只重试 `is_retryable()` 的错误，`max_retries` 上限，退避由 `handle_retryable_response_stream_error` 做；
- **计划**：plan item 除了 `update_plan` 工具，还会从消息分段里推导（`handle_plan_segments` `:1626`）。

### 我们的 Engine 现在的差距

| 能力 | Codex | 我们 | 价值 / 成本 |
|---|---|---|---|
| 并行工具调用 | ✅ 读写锁闸门 | ✅ 读写锁闸门（`Engine` + `Tool::supports_parallel`） | **高 / 中**：多工具回合快一倍以上 |
| 可重试错误退避 | ✅ | ✅ 指数退避（已发增量不重试） | **高 / 低**：`ModelError::Upstream` 已有分类，加循环即可 |
| 中途插话（steering） | ✅ 输入队列 | ❌ | 中 / 中 |
| 工具面冻结（步内快照） | ✅ `StepContext` | ✅ `ToolSurface`（`21f5027`） | — 已做 |
| 滚动压缩 | ✅ 回合内 | ❌（middleware 留了钩子） | 高 / 高（依赖真实 token 计数） |
| 模型降级 | ✅ | ❌ | 低 / 中 |

**已完成**：并行工具、重试、工具面冻结。
**剩余顺序**：steering → 压缩（要等真实模型与长对话数据）。

## 4. 对线上契约的影响

| 项 | 决定 |
|---|---|
| `Thread.runtime` | **不加**。所有线程同一个 harness |
| `Turn.runtime_session_id` | **不加**。会话状态就是我们的 items |
| `GET /v1/runtimes` | **不做**。没有可选的 runtime |
| 能力声明 | 不需要：前端面对的是固定能力集；个别工具的能力由工具 schema 表达 |

**线的形状因此更简单**：Thread / Turn / Item + 5 个事件 + 9 个错误码，没有"按 harness 分支"这件事。

## 5. 将来若要加第二个 harness

保留的接缝（现在不用，但别堵死）：

1. `Turn` 里留一个**内部**字段记录"这回合由哪个执行器跑的"（不出现在 API）；
2. `AgentSession` 这个概念先不引入，但 `roostbot-agent::Engine` 已经把
   "模型调用 / 工具执行 / 事件出口"三者解耦（`Model` / `Tool` / `AgentSink` trait），
   真要接第二个执行器时是新增实现，不是重构。

判断条件（写入 ADR 0010）：只有当"某个外部 harness 的能力明显超过我们能维护的 loop，
且我们的差异化能力已全部能通过 MCP/工具注入"时，才重新引入多 runtime。
