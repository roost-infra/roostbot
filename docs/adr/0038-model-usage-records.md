# ADR 0038：逐模型用量记录（`Usage.model_usage[]`）

- 状态：已接受
- 日期：2026-11-30
- 相关：issue #229、[ADR 0031](0031-model-fallback-chain.md)（降级链）、
  `crates/roostbot-core/src/usage.rs`、`contract/usage.md`、
  `docs/design/model-usage.md`

## 结论

1. **持久化进 `runs.usage` 的 JSON，不新建表**：新增
   `Usage.model_usage: Vec<ModelUsage>`（`serde(default)`，空列表不序列化）。
   `runs.usage` 本来就是 `Usage` 的 JSON 形状，旧行 / 旧客户端不需要迁移就能读。
2. **每次成功模型调用记一条**：`call_id / provider / model / input_tokens /
   output_tokens / cache_read_tokens / cache_write_tokens / estimated / byok /
   source`。降级前后**分别记**，不按模型合并；模型身份取自实际接住这次调用的
   候选（目录 key + provider），不是起跑时选的主模型。**摘要压缩**复用主模型
   句柄、也是一次真实调用：`response.usage` 经 `CompactionOutcome` /
   `CompressionReport` 回传引擎，单列一条并计入聚合值。
3. **顶层聚合值按同一口径累加**：`Usage` 原有的 input/output/cache 继续按步
   累加；子代理归集时 token 取**条目求和**并入，`steps` / `model_ms` /
   `model` / `fallbacks` 保持本 run 自己的事实。`Usage::model_usage_sum()` 是
   逐模型求和的唯一口径，`model_usage_is_consistent()` 对账；不一致时引擎 `WARN`。
4. **估算值沿用现有规则**：条目上的 `estimated = true` 不参与计费
   （`ModelUsage::billable() == 0`）。
5. **子代理归集到父 run**：子代理在存储上是独立 run；其条目带
   `source = "subagent"`。父 run 在**终态收口时**（`conversation.rs` 写
   `TurnFinished` 前）把本回合已结束直接子代理的条目并入父 `runs.usage`，并把
   token 计入父 run 的聚合值。归集只做一次（`interrupted` 的 park / 审批中断
   run 不归集，最终终态 run 才归集），递归子代理在子 run 上已有同样归集。
6. **去重靠 `call_id`**：父 run 的条目是子 run 原始条目的副本，`call_id` 相同。
   计价侧按 `call_id` 去重后只计一次；父 run 的聚合 token 已含这些调用，不能再
   把子 run 的条目独立加一遍。旧数据没有 `call_id`（`null`），无跨 run 副本，
   逐条计入。

## 代价 / 已知限制

- 失败调用没有 provider 上报的 usage，因此没有条目；`model_usage` 记录的是
  **实际消耗 token 的调用**，不是"尝试过的模型"。
- `byok` 字段先落地为 `false`：目录解析当前只读部署的 provider 环境变量，
  还没有区分平台 key / 用户 key 的路径；接线后由起跑方
  `Engine::with_usage_byok` 显式标记。
- **两个读出口不同形**：`turn_completed.usage`（SSE `RunFinished`）是引擎收口
  时的**自身**用量；`runs.usage` 落库前才做子代理归集。计费以 `runs.usage`
  为准，`turn_completed` 继续反映"这一回合模型循环花了多少"。
- **父 run 先于子代理结束**（spawn 后不 wait 直接结束回合）时，子代理用量留在
  子 run 上，不追补到父 run；子 run 的 `model_usage` 仍可用于计价。
- 只归集 `parent_turn_id == 本回合` 的直接子代理；更早回合派生、后续用 `send` /
  `resume` 复用的子代理线程，其新回合用量不会被重新归集到旧回合。
- 归集只并 token 与条目，**不并** `steps` / `model_ms`：父线程的
  `GET /threads/{id}/usage` 里 token 汇总会包含子代理用量（同 run 要求），
  而 `tokens_per_sec`（`Σ output / Σ model_ms`）会因分子变大而偏高；它们是
  派生观察值，计价与账单只认 `model_usage[]`。若产品要"只显示主会话用量"，
  需要另开字段区分，不能改回不归集。

## 何时重估

- Console 需要 `turn_completed` 与 `runs.usage` **完全同形** → 把归集提前进
  引擎（需要引擎认识子代理登记与子 run 用量）；
- 目录解析开始使用用户自带 key → 接线 `byok`；
- 单 run 条目数量变大、需要按模型 / 来源做 SQL 聚合 → 迁到
  `run_model_usage` 表。
