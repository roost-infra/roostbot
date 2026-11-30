# 逐模型用量记录（`Usage.model_usage[]`）设计说明

- 相关：issue #229、ADR 0038、契约样例 `contract/usage.md`、
  `crates/roostbot-core/src/usage.rs`、`crates/roostbot-agent/src/engine.rs`、
  `crates/roostbot-api/src/subagent_usage.rs`
- 目标：Roost Console 按 `model_usage[]` 计价；roostbot 只上报**用量事实**，
  不算钱（`docs/design/harness-business-split.md` §3.3）。

## 1. 字段与默认值

`Usage` 新增 `model_usage: Vec<ModelUsage>`（`serde(default)`，空列表不序列化）。
`ModelUsage` 字段见 `contract/usage.md`。默认值规则：

| 字段 | 缺省行为 |
|---|---|
| `Usage.model_usage` | 旧 JSON 读成空列表；空列表不回写，旧行 / 旧客户端形状不变 |
| `ModelUsage.call_id` | 旧数据为 `None`；新条目由 `ModelUsage::from_usage` 生成 UUID v7 |
| `ModelUsage.provider` | 未知为 `None`，不用 `label()` 冒充 provider |
| `ModelUsage.estimated` / `byok` | `false` |
| `ModelUsage.source` | `None` = 主回合；`"subagent"` = 子代理调用 |

**估算条目规则**（沿用既有口径）：`estimated = true` 的条目只是估算值，
`ModelUsage::billable() == 0`，计价侧必须跳过。条目上的 `estimated` 与顶层
`Usage.estimated` 同源；估算调用不能因为带了模型身份就变成可计费。

## 2. 每次调用一条，不按模型合并

引擎在模型循环里**每个成功响应**切一条条目：

- 主模型与降级候选**分别记**（同一模型被调用两次也是两条）；
- 条目里的 `model` / `provider` 来自**实际接住这次调用的候选**，不是起跑时选的
  主模型；
- 摘要压缩（`context compaction`）复用主模型句柄，但它是独立的一次模型调用：
  `ModelCompactor` 保留 `response.usage`，经 `CompactionOutcome` /
  `CompressionReport` 回传引擎，引擎把它单列为一条 `model_usage` 并计入顶层
  聚合值（`crates/roostbot-agent/src/engine.rs` 的压缩接线）；
- 失败调用没有 provider 上报的 usage，因此没有条目——记录的是"实际消耗 token
  的调用"，不是"尝试过的模型"。

## 3. 聚合与对账

顶层 `Usage` 的 `input_tokens` / `output_tokens` / `cache_read_tokens` /
`cache_write_tokens` 继续按步累加，是 UI / 观测的既有口径。
`Usage::model_usage_sum()` 是逐模型求和的唯一实现；
`Usage::model_usage_is_consistent()` 对账，不一致时引擎 `WARN`
（`log_turn_usage`）。**空 `model_usage` 视为一致**：旧数据没有条目可对账。

`Usage::absorb_model_usage()` 只并条目与四个 token 计数；`steps` / `model_ms` /
`model` / `fallbacks` 是每个 run 自己的事实，不随子代理归集变化。

## 4. 子代理归属

### 存储形态

子代理就是**另一个 thread**（ADR 0006），在存储上是独立 run
（`crates/roostbot-api/src/subagent_spawner.rs`）。子代理回合的引擎带
`usage_source = "subagent"`，其条目 `source` 因此可区分。

### 归集时机与位置

`wait_agent` 可能把父回合 park 掉（父 run 先以 `interrupted` 收口），续跑再开
一个新 run；子 run 结束时不一定存在"正在跑的父 run"可写。所以归集放在**父 run
终态落库前**（`conversation.rs` 的 `TurnFinished` 之前）：

1. 只对**终态** run（`completed` / `failed` / `cancelled`）归集；`interrupted`
   的 park / 审批中断后面还会续跑，提前归集会让同一批调用出现在多个 run 上。
   同一回合最终只有一个终态 run，因此**每回合恰好归集一次**。
2. 取本线程 `subagents` 里 `parent_turn_id == 本回合` 且已终态的直接子代理，
   读其线程的 `usage_facts`（所有 run 的 `Usage`），把**有条目的** run 并入
   父 run：条目原样搬（`call_id` / `source` 不变），token 取条目求和。
3. 子代理自己派生的孙代理在子 run 收口时已按同一规则归集进子 run，父 run 读到的
   子 run 用量因此是**递归聚合**的结果，不会漏也不会重复叠加。

### 去重（避免重复计价）

父 run 的 `model_usage[]` 与子 run 的原始记录是**同一批调用**的两份副本，
`call_id` 相同。Console 必须按 `call_id` 去重后计价：父 run 的顶层聚合 token
已经包含这些调用，不能再把子 run 的条目独立加一遍。旧数据没有 `call_id`
（`null`），不存在跨 run 副本，逐条计入即可。

### 两个读出口

- `turn_completed.usage`（SSE `RunFinished`）：引擎收口时的**自身**用量；
- `runs.usage`（`GET /api/v1/runs/{id}`、`GET /api/v1/threads/{id}/usage`）：
  落库前已完成子代理归集，计费以它为准。

`turn_completed` 不含归集是刻意的：归集发生在引擎返回之后（需要查子代理登记与
子 run 用量），前端在 `turn_completed` 看到的 token 仍是"这一回合模型循环花了
多少"；Subagent 用量在子线程自己的 `turn_completed` 里已经出现过。

## 5. 已知限制

- 父 run 在子代理**结束前**就收口（spawn 之后不 wait、直接结束回合）时，那部分
  子代理用量留在子 run 上，不追补到父 run；子 run 的 `model_usage` 仍可用于计价。
- 只归集 `parent_turn_id == 本回合` 的直接子代理：更早回合派生、后续用 `send` /
  `resume` 复用的子代理线程，其新回合用量不会被重新归集到旧回合。
- 失败父回合没有可信用量（`runs.usage` 为 `null`），不做归集。
- 归集只并 token 与条目，不并 `steps` / `model_ms`：父线程
  `GET /threads/{id}/usage` 的 token 汇总会包含子代理用量（同 run 要求），
  `tokens_per_sec` 会因分子（output）变大而偏高；它是派生观察值，计费与账单
  只认 `model_usage[]`。若产品要"只显示主会话用量"，需要另开字段区分。

## 6. 测试

- `roostbot-core`：`from_usage` 生成唯一 `call_id`；`absorb_model_usage` 的
  token / 条目 / 来源保留与对账；旧 JSON 兼容与往返。
- `roostbot-agent`：压缩摘要调用的 usage 落成独立条目并计入聚合值；单模型 /
  fallback / 子代理来源三组条目记录。
- `roostbot-compaction`：`ModelCompactor` 保留摘要响应 usage；
  `CompressionHook` 把用量带进 `CompressionReport`（摘要被预算兜底替换时也不丢）。
- `roostbot-api`：`subagent_usage` 的纯归集函数；父 run 收口端到端测试
  （内存存储 + 已终态子代理 → 父 `runs.usage` 含 `source = "subagent"` 条目且对账通过）。
