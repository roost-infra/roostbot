# `Usage` 契约：聚合用量 + 逐模型 `model_usage[]`

- 相关：issue #229、ADR 0038、`docs/design/model-usage.md`、
  `crates/roostbot-core/src/usage.rs`
- 状态：加性字段（旧客户端 / 旧库不需要迁移）

## 形状

`Usage` 随 `turn_completed.usage`（SSE `RunFinished`）与持久化的 `runs.usage`
（`GET /api/v1/runs/{id}` 的 `usage`）一起出现。`model_usage` 是**加性字段**：
空列表不序列化，旧客户端看到的 JSON 与引入前逐字节相同。

非空样例（一个回合：主模型两次成功调用 + 一次摘要调用 + 一次被归集的子代理调用）：

```json
{
  "input_tokens": 3100,
  "output_tokens": 620,
  "cache_read_tokens": 2048,
  "cache_write_tokens": 0,
  "estimated": false,
  "steps": 2,
  "model_ms": 3210,
  "model": "deepseek-chat",
  "fallbacks": 0,
  "model_usage": [
    {
      "call_id": "0192f0c4-58b2-7c3a-9b6e-0f4c7a1d2e01",
      "provider": "deepseek",
      "model": "deepseek-chat",
      "input_tokens": 1000,
      "output_tokens": 200,
      "cache_read_tokens": 1024,
      "cache_write_tokens": 0,
      "estimated": false,
      "byok": false
    },
    {
      "call_id": "0192f0c4-58b2-7c3a-9b6e-0f4c7a1d2e02",
      "provider": "deepseek",
      "model": "deepseek-reasoner",
      "input_tokens": 1000,
      "output_tokens": 300,
      "cache_read_tokens": 1024,
      "cache_write_tokens": 0,
      "estimated": false,
      "byok": false
    },
    {
      "call_id": "0192f0c4-58b2-7c3a-9b6e-0f4c7a1d2e03",
      "provider": "deepseek",
      "model": "deepseek-chat",
      "input_tokens": 100,
      "output_tokens": 20,
      "cache_read_tokens": 0,
      "cache_write_tokens": 0,
      "estimated": false,
      "byok": false
    },
    {
      "call_id": "0192f0c4-58b2-7c3a-9b6e-0f4c7a1d2e04",
      "provider": "deepseek",
      "model": "deepseek-chat",
      "input_tokens": 1000,
      "output_tokens": 100,
      "cache_read_tokens": 0,
      "cache_write_tokens": 0,
      "estimated": false,
      "byok": false,
      "source": "subagent"
    }
  ]
}
```

## 字段

顶层计数字段（`input_tokens` / `output_tokens` / `cache_read_tokens` /
`cache_write_tokens` / `estimated` / `steps` / `model_ms` / `model` /
`fallbacks` / `image_count` / `image_bytes`）语义不变，`model_usage` 是**逐次
模型调用**的切片：

| 字段 | 类型 | 默认 / 序列化 | 含义 |
|---|---|---|---|
| `call_id` | string | 旧数据为 `null` 时不序列化 | 一次调用的稳定标识（UUID v7）。归集到父 run 的副本沿用同一个值，计价按它去重 |
| `provider` | string | `null` 时不序列化 | 目录（`models.json`）里的 provider 名；未知时不编造 |
| `model` | string | 必填 | 目录 key（不是 provider 的 `model_id`） |
| `input_tokens` | number | 必填 | provider 上报的输入 token（含缓存命中部分） |
| `output_tokens` | number | 必填 | provider 上报的输出 token |
| `cache_read_tokens` | number | 必填 | 命中提示缓存的输入 token |
| `cache_write_tokens` | number | 必填 | 写入缓存的输入 token |
| `estimated` | bool | 默认 `false` | 来自估算而非 provider 上报；**估算条目不参与计费**（`billable() == 0`） |
| `byok` | bool | 默认 `false` | 是否使用用户自带 key；目录解析区分平台 / 用户 key 前恒为 `false` |
| `source` | string | `null` 时不序列化 | `null` = 主回合；`"subagent"` = 子代理派生的调用 |

## 生成与聚合规则

1. **每次成功响应一条**：引擎在模型循环的每一步切一条；降级前后分别记，
   **不按模型合并**（同一模型多次调用也各一条）。
2. **摘要压缩的模型调用也记一条**：上下文摘要复用主模型句柄，但它是独立的一次
   调用，不并入主调用条目；token 计入顶层聚合值（issue #229）。
3. **顶层聚合与逐模型求和一致**：
   `Σ model_usage.{input,output,cache_read,cache_write}_tokens` 必须等于
   `Usage` 顶层同名字段；引擎在不一致时 `WARN`（`model_usage_is_consistent()`）。
4. **失败调用没有条目**：拿不到 provider 上报的 usage 就不记，`model_usage`
   记录的是"实际消耗 token 的调用"，不是"尝试过的模型"。
5. **子代理归集**：子代理在存储上是独立 run；其条目带 `source = "subagent"`。
   父 run 在**终态收口时**把本回合已结束子代理的条目归集进自己的
   `runs.usage.model_usage`，并把 token 计入顶层聚合值。父 / 子 run 的两份
   副本 `call_id` 相同。

## 计价侧的硬规则（issue #229 / #230）

- 计价只认 `model_usage[]`；`estimated = true` 的条目跳过。
- **按 `call_id` 去重**：同一笔调用可能同时出现在子 run 的原始记录与父 run 的
  归集副本里；按 `call_id` 去重后只计一次。旧数据没有 `call_id`（`null`），
  不会出现跨 run 的副本，直接逐条计入。
- 父 run 的顶层聚合 token 已包含被归集的子代理调用，**不要**再单独把子 run
  的 `model_usage` 加一遍。
- `turn_completed.usage` 是引擎收口时的**自身**用量（不含父 run 归集）；
  `GET /api/v1/runs/{id}` 读到的 `runs.usage` 才含归集结果。两者对"本回合
  自己跑了几步 / 上下文用了多少"仍同源，计费以 `runs.usage` 为准。
