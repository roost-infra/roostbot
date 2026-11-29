# ADR 0023：thread retry —— 新回合续跑 + retry 帧

- 状态：接受
- 日期：2026-11-29
- 相关：issue #122、#82（第二部分前置）、ADR 0013（items 即历史）、
  `docs/contracts/api-v1.md` §3/§4

## 结论

`POST /api/v1/threads/{thread_id}/retry` 重跑**线程最新一个失败 run 的那次对话**：
它新增一个 turn，**不**写新的 user item、**不**改写旧 turn，`runs.retry_of_turn_id`
指回失败 turn。引擎从已投影的历史继续跑（与审批续跑同一形状）。

同时新增线上帧 `retry`（可重试失败）与 `turn_completed.recovery`（`retry`），
把「这次失败能用哪个动作恢复」告诉客户端。

## 四个设计点

### 1. 重跑的是什么

**失败 turn 的整段历史**，以「新增 turn」的方式续跑：

- 新 turn `prompt = None`、无 `resume` 调用，模型看到的历史到失败 turn 为止
  （含它已落库的 user item 与部分输出）；
- 不复制 user item：历史里那句提问只出现一次，前端按 turn 分组时新 turn
  从 assistant 侧开始（与审批续跑完全同形）；
- 旧 turn 的 items 一条不动（ADR 0013）。

为什么不是「重发最后一条 user 消息」：那会把同一句提问在历史里写两遍，模型
上下文里出现连续的 user/user，前缀缓存也整段失效。为什么不是「改写旧 turn」：
历史是真相，改写会破坏审计与前端回放。

### 2. 幂等

数据库是权威，三层一起生效：

1. `runs.retry_of_turn_id` 上的**部分唯一索引**：一个失败 turn 最多被重试一次。
   重复请求在插入时撞唯一键，回 **409 `retry_already_started`** 并带上已存在的
   `run_id`（客户端可订阅它，不必再点）；
2. `run_id`（可选）必须等于线程**最新** run；否则 **409 `retry_stale`**。
   这条挡住「重试已经重试过、或已经发了新消息」的旧点击；
3. `runs_one_running_per_thread` 仍是起跑 CAS：线程正忙 → **409 `turn_in_progress`**。

允许的入口状态只有 `failed`（含崩溃清扫的 `failed/interrupted`）。`completed` /
`cancelled` / `interrupted`（审批待答）都拒绝：`retry_not_failed`。

### 3. SSE 帧

**需要独立的 `retry` 帧**，不复用 `turn_completed`：

```
event: retry
data: {"run_id":"…","thread_id":"…","seq":N,"type":"retry",
       "error_type":"upstream_error","message":"…","auto_retry":true,
       "retry_count":1,"max_retries":3,"recovery":"retry"}
```

- 触发条件：引擎在**一轮内重试耗尽**后仍因 `ModelError::Upstream`（网络 / 429 /
  5xx）失败。其它失败（模型拒绝、上下文超长、step limit）不发；
- `retry_count` 恒为 1：重试是**新 turn**，每次失败都是那个 turn 的第一次尝试；
  客户端自己数它自动重试了几次（与 `autoRetry.ts` 的 `spent` 一致）；
- `max_retries = 3`：客户端自动重试预算（服务端策略常量
  `DEFAULT_AUTO_RETRY_MAX`；客户端另有自己的 3 次上限）；
- 紧跟着的 `turn_completed`（`status=failed`）带 `recovery: "retry"`；不可重试的
  失败不带 `recovery` 字段（旧客户端忽略未知字段 / 缺省字段）。

**`resend` 不在本 ADR 实现**：它表示「服务端从未起过 run」，发生在 HTTP 准入
失败（409/429），根本没有 SSE 流。等 #82 第二部分决定 HTTP 错误 detail 的形状
时再加；本批不发明一个没人消费的字段。

### 4. 预算与审批

- retry 是新回合：正常过准入（`ROOSTBOT_MAX_INFLIGHT_TURNS`）、正常记 usage；
  `max_retries` 是**客户端的重试预算**，不占服务端预算；
- 审批待答的 `interrupted` turn 不能 retry（`retry_not_failed`）：那要用户先作答，
  重跑只会把同一个审批再弹一次；
- 新 turn 沿用线程的 bot 身份 / 模型 / 技能 / 记忆范围，与「续跑」一致；
- P0 **不收**客户端手里的附件 / widget 上下文（`additional_context` 被忽略）：
  它们在失败请求的客户端内存里，重放服务端已落库的历史是当前唯一真相。

## 代价

- 失败 turn 与重试 turn 在 UI 上是两个 turn：原始失败气泡仍会显示一次
  （历史不可改），前端需要按 `retry_of` 收敛（#82 第二部分）。
- `retry` 帧只覆盖模型上游失败；工具超时 / 沙箱未就绪等「预代理失败」目前会
  以普通 `turn_completed.failed` 结束，客户端只显示手动 Retry。
- 每次重试一个新 turn，turn 列表会多一条；这是 ADR 0013 的必然代价。

## 何时重估

- 前端需要在同一条 turn 上显示「第 N 次尝试」时：把 `retry_of_turn_id` 链的
  深度算进 `retry_count`（或加 attempt 列），而不是恒为 1；
- 需要服务端自动重试（不经客户端）时：在 `spawn_run` 收口处按 `retry` 帧的
  分类直接开新 turn（要同时定义服务端预算与退避）；
- 需要重试时带客户端附件时：给 retry body 增加与发送同形的 `additional_context`
  并在新 turn 里物化成一条 user item（届时必须重新定义「不复制 user item」）。
