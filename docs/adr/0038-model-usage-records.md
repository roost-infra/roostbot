# ADR 0038：逐模型用量记录（`Usage.model_usage[]`）

- 状态：已接受
- 日期：2026-11-30
- 相关：issue #229、[ADR 0031](0031-model-fallback-chain.md)（降级链）、
  `crates/roostbot-core/src/usage.rs`

## 结论

1. **持久化进 `runs.usage` 的 JSON，不新建表**：新增
   `Usage.model_usage: Vec<ModelUsage>`（`serde(default)`，空列表不序列化）。
   `runs.usage` 本来就是 `Usage` 的 JSON 形状，旧行 / 旧客户端不需要迁移就能读。
2. **每次成功模型调用记一条**：`provider / model / input_tokens / output_tokens /
   cache_read_tokens / cache_write_tokens / estimated / byok / source`。
   降级前后**分别记**，不按模型合并；模型身份取自实际接住这次调用的候选
   （目录 key + provider），不是起跑时选的主模型。
3. **顶层聚合值不变**：`Usage` 原有的 input/output/cache/steps/model_ms 继续
   按步累加，UI / 观测不受影响。`Usage::model_usage_sum()` 是逐模型求和的
   唯一口径，`model_usage_is_consistent()` 对账；不一致时引擎 `WARN`。
4. **估算值沿用现有规则**：条目上的 `estimated = true` 不参与计费
   （`ModelUsage::billable() == 0`）。
5. **子代理来源可区分**：子代理在存储上是独立 run；其条目带
   `source = "subagent"`，普通回合为 `None`。本期不把子 run 的条目合并进父
   run 的 `runs.usage`（避免同一笔用量在两个 run 上被重复计价）。

## 代价 / 已知限制

- 失败调用没有 provider 上报的 usage，因此没有条目；`model_usage` 记录的是
  **实际消耗 token 的调用**，不是"尝试过的模型"。
- `byok` 字段先落地为 `false`：目录解析当前只读部署的 provider 环境变量，
  还没有区分平台 key / 用户 key 的路径；接线后由起跑方
  `Engine::with_usage_byok` 显式标记。
- 子代理用量记在子 run 上，父 run 只保留自己的条目；若 Console 需要按父
  run 汇总子代理，需要在计价侧沿 `threads.parent_thread_id` 关联，或在后续
  改动里做 DB 级合并（要考虑去重）。

## 何时重估

- Console 需要按父 run 一行计价（而不是按 run 逐条）→ 增加子 run 汇总；
- 目录解析开始使用用户自带 key → 接线 `byok`；
- 单 run 条目数量变大、需要按模型 / 来源做 SQL 聚合 → 迁到
  `run_model_usage` 表。
