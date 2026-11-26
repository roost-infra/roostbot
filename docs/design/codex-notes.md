# 从 Codex 源码里拿什么（以及不拿什么）

参考对象：本机 `/Users/hjx/codex/codex-rs`，**124 个 workspace member、2607 个 `.rs`、约 116 万行**。
它和 roostbot 的形态最接近：Rust、多 provider、沙箱执行、thread/turn 模型、有子代理。
下面只记对 roostbot 有决策价值的结论，行号与路径以该 checkout 为准。

---

## 1. Crate 布局：124 个，我们知道为什么，但**不照抄**

Codex 的划分粒度（`codex-rs/Cargo.toml` 的 members）：

| 层 | 代表 crate | 作用 |
|---|---|---|
| 线协议 | `protocol`、`app-server-protocol`、`exec-server-protocol` | 对内（Op/EventMsg）与对外（app-server）两套协议分开 |
| 核心 | `core`、`core-api`、`core-plugins`、`core-skills` | 会话、回合、工具调度 |
| 工具与执行 | `tools`、`exec`、`execpolicy`、`shell-command`、`apply-patch` | 工具与进程策略 |
| 沙箱 | `sandboxing`、`linux-sandbox`、`windows-sandbox-rs`、`bwrap` | 平台隔离各成一个 crate |
| 状态 | `state`、`thread-store`、`agent-graph-store`、`rollout` | 线程持久化、spawn 图、回滚日志 |
| 模型接入 | `model-provider`、`model-provider-info`、`models-manager`、`openai-models`、`ollama`、`lmstudio` | 每家 provider 一个 crate |
| 应用 | `cli`、`tui`、`app-server` | 传输与界面 |

**判断**：这种粒度是"百人团队 + 编译时间 + 平台差异"逼出来的，不是一个新项目该有的起点。
它真正值得学的是**三条边界**：

1. **协议与核心分开**（`protocol` 不依赖 `core`）——我们的 `roostbot-protocol` 已经这样。
2. **工具与循环分开**（`tools` 不依赖会话）——本次新增 `roostbot-tools` 即此。
3. **线程存储与调度分开**（`thread-store`、`agent-graph-store` 只存不调度）——我们的 `roostbot-db` 承担。

roostbot 保持 7 个 crate：`core / protocol / db / agent / tools / api / apps`。
**什么时候才拆**：某个 crate 编译超过 30 秒，或出现"为了不依赖 A 而复制代码"，再拆。

---

## 2. Loop：`Submission` 队列 → 单线程 `submission_loop` → 回合

Codex 的循环不是一个 `while` 里调模型，而是**把外部输入统一成 `Op` 队列**：

```
调用方（TUI / app-server / MCP） ──Op──► mpsc ──► submission_loop ──► 回合
                                                          │
                                              EventMsg ◄──┘（每条事件带 turn_id）
```

关键点（`core/src/session/handlers.rs:712` 的 `submission_loop`）：

- **所有输入都是 Op**：`UserInput`、`Interrupt`、`ExecApproval`、`PatchApproval`、
  `InterAgentCommunication`、`ThreadRollback`……"用户插话"和"审批回答"走同一条队列，
  所以**不存在"回合跑到一半无法插入"**的情况。
- **每条事件带 `turn_id`**，前端按回合聚合，不用靠顺序猜。
- **`Op::Interrupt` 是队列里的普通消息**，不是从外部掐断 future —— 这让取消可测试、可回放。

**我们现在的差距**：`Engine::run` 一次跑到底，中间没有输入通道，所以：
- 用户插话（steering）做不了；
- 审批只能"中断整个回合、下一回合再继续"；
- 取消只能 drop future。

**结论**：这个模式值得抄，但**先抄一半**——把 `TurnCtx` 的 sink 单向输出改成
"sink（出）+ input 通道（入）"，等做 steering 时再上完整的 Op 队列。
本次没有改，因为前端还没提这个需求；记在下面的"下一步"。

---

## 3. 多 Agent：一个 agent 就是一个 thread

这是 Codex 最值得抄的设计，也是我们这次落地的部分。

| 概念 | Codex 的位置 | 说明 |
|---|---|---|
| agent = thread | `core/src/thread_manager.rs:743` `spawn_subagent` | 子代理是**另一个 thread**，有自己的 rollout 与自己的一条事件流 |
| 派生方式 | `spawn_subagent(forked_from_thread_id, options)` | 从父线程 **fork 已持久化的历史**（`options.initial_history`），可截断到最近 N 轮 |
| 协作工具 | `core/src/tools/handlers/multi_agents*/` | `spawn_agent` / `send_message` / `wait` / `close_agent` |
| 参数 | `spawn.rs:226` | `{ message, items, agent_type, model, reasoning_effort, service_tier, fork_context }` |
| 返回 | 同上 | `{ agent_id, nickname }` |
| 角色 | `core/src/agent/role.rs` | spawn 时把 role 作为一层配置叠上去（提示词/模型/工具面），之后不可变 |
| 关系图 | `agent-graph-store` | 每条 spawn 边是 `ThreadSpawnEdgeStatus::{Open, Closed}` |
| 限流 | `core/src/agent/registry.rs` | 注释原文：限制"每个用户会话的子代理（thread）总数"，全会话共享 |
| 通信协议 | `protocol::InterAgentCommunication` + `EventMsg::ThreadSpawn` | Spawn / Message / Followup / Result 四种 |

### 我们采纳了什么

本次提交（`crates/roostbot-agent/src/subagent.rs` + `crates/roostbot-tools/src/subagent.rs`）：

- `SubAgentSpec { task, role, fork_context }` —— 保留 `fork_context` 语义（默认 false：干净上下文更便宜）。
- `SubAgentHandle` 里**同时带 parent_thread_id 与 parent_turn_id**，为"子代理结果回到哪个回合"留好位置。
- 四个工具，参数形状对齐 Codex；**刻意去掉** `model` / `reasoning_effort` / `service_tier` 覆盖 ——
  模型不该在运行时把自己换成更贵的模型，这些交给角色决定。
- `WaitOutcome` 区分 `Completed` / `Failed` / `TimedOut`，超时不算失败（Codex 的 `WaitAgentResult` 同样如此）。
- 子代理的事件走 `Lane::Task(thread_id)`，不需要新增事件类型 —— 与 dsalpha 的 lane 设计一致。

### 我们没采纳的

| 没做 | 理由 |
|---|---|
| fork 历史 | 我们现在没有 rollout 存储，历史就在 `events` 表；等做"从某回合分叉"时再说 |
| `agent-graph-store` 独立 crate | 现在只有一层父子关系，`threads.parent_thread_id` 一列就够；等要"一个子代理挂多个父"再拆 |
| nickname | Codex 给子代理取人类昵称用于文案；我们没有多语言 UI 需求 |
| `InterAgentCommunication` 作为协议类型 | 我们的事件流已经是 JSON + `Lane`，加一个内部协议类型收益不大 |

---

## 3.5 两套协议：已落地

看完 Codex 的 `app-server-protocol` 之后，我们把"内部事件 / 线上事件"分开了：

| 层 | crate | 内容 |
|---|---|---|
| 内部 | `roostbot-agent::event` | `AgentEvent`（RunStarted / TextDelta / ToolCallStarted / ToolCallFinished / Interrupted / RunFinished） |
| 映射 | `roostbot-wire` | `FrameMapper::to_frame(record)`，纯函数 + 单测 |
| 线上 | `roostbot-protocol` | `Event` / `Frame` / `Lane` / 游标 / SSE 编码 |

判定规则（写进代码注释了）：**这条信息是给"谁在跑、跑了什么、花多少"用的 → 内部；
是给"用户屏幕上出现什么"用的 → 线上。**
副产品：`KeepAlive` 从引擎里消失了——它本来就不该是引擎的事件，是传输层的心跳。

**更新（ADR 0008）**：前端确认可以同期重写后，我们把对象模型也搬过来了 ——
`roostbot-protocol` 现在就是 `Thread / Turn / Item` + `item_started / item_delta / item_completed`，
`roostbot-wire` 从无状态映射升级为有状态的 item 组装器（对应 Codex 的 `item_builders.rs`）。
传输仍用 HTTP + SSE 而不是 JSON-RPC over stdio，因为我们的客户端是浏览器。

## 4. 另外两个可以晚点抄的

- **`input_queue.rs` + `turn.rs` 的"回合中输入"**：与第 2 节的 Op 队列是同一件事。
- **`compact*.rs` 的六七个文件**：Codex 把压缩拆成 inline / remote / v2 / token_budget 多套，
  说明压缩是最容易长歪的地方。我们做压缩时应该一开始就把"预算计算"与"摘要调用"分开。

---

## 5. 下一步（按投入产出排序）

1. **`roostbot-runtime`**：实现 `SubAgentSpawner` —— 每次 spawn 起一个 `Engine` run，
   lane = `Task(child_thread_id)`，事件转发到父 sink 与 `events` 表。这样四个工具就是真的了。
2. **Turn 输入通道**：`TurnCtx` 加 `input: mpsc::Receiver<TurnInput>`，先支持 `Interrupt`，
   再支持 `UserMessage`（steering）。
3. **角色**：`AgentRole { name, prompt, tools, model }`，从配置加载，spawn 时套用。
4. **子代理并发上限**：照 Codex 的 registry，按会话计数，超限时 `spawn_agent` 返回可读错误。
