# ADR 0016：子代理运行层——真实 spawner + 登记表

- 状态：接受
- 日期：2026-11-27

## 背景

ADR 0006 定了"一个 agent 一个 thread"，但只落了协议：`SubAgentSpawner` 只有测试用
`FakeSpawner`，`spawn_agent / send_message / wait_agent / close_agent` 四个工具调了
没有执行者，`PUT / DELETE /subagents/{name}` 也一直以 405 挡着。

回合运行层（`turn::start_turn`）已经有了：建线程、准入、落库、起引擎、`RunHub`
广播与取消。所以真实 spawner 是**接线**，不是新引擎。

## 决策

1. spawn = 建子线程（`parent_thread_id` = 父线程、owner 与 bot 身份继承父线程）
   + `turn::start_turn` + 后台订阅 `RunHub` 等终态；
2. 完成通知写**父线程**一条 `ItemKind::SubAgentResult { child_thread_id, status, summary }`
   （新 item 类型，`serde(default)` 兼容旧帧）；若父 run 还在，同时走
   `RunHub::emit_live` 广播一条 `item_completed`；
3. 新增登记表 `subagents`（迁移 0026），只为线程列表达不了的三件事：
   短名字 `sa-…`、并发槽位、深度/终态。子代理**不是**新实体，历史仍在线程里；
4. 并发上限写进数据库：`(parent_thread_id, slot) where status = 'running'` 的
   部分唯一索引。默认 3，可配 `ROOSTBOT_SUBAGENT_MAX_CONCURRENCY`；
5. 深度默认 2，可配 `ROOSTBOT_SUBAGENT_MAX_DEPTH`；超限在**建线程之前**拒绝；
6. `PUT` 取消（幂等：已结束 → `200 finished`），`DELETE` 移除（取消 + 解除
   `threads.parent_thread_id` + 删登记行，**不删线程**，`204`）；
7. 没有数据库时保持 `FakeSubAgentSpawner`：内存存储随进程消亡，后台子回合没有
   可恢复语义。

## 代价

- 完成通知是**父线程的 item**，不会插进父回合已经冻结的模型上下文；父代理要从
  `wait_agent` 的工具结果里拿结论（与 Codex 的 completion message 相近但不合并进
  正在跑的请求）。
- 槽位与深度依赖登记行；手工 `POST /threads` 造出来的"子线程"没有登记行，
  写面仍可操作（按线程 id 解析），但不受并发上限约束。

## 何时重估

- 需要把完成通知真正注入父回合的下一步（而不是等父代理主动 `wait`）时，
  在引擎的 model 请求前加一个 `inject_completions` 中间件；
- 需要"一个子代理挂多个父"或从任意回合 fork 历史时，再引入独立的 spawn 图存储
  （ADR 0006 的原始条件）。
