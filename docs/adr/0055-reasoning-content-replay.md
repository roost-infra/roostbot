# ADR 0055：assistant 的 `reasoning_content` 只在带工具调用时随消息回放

- 状态：接受
- 日期：2026-12-10

## 结论

`Message.reasoning` 就是 provider 要的 `reasoning_content`：OpenAI 兼容适配器在
assistant 分支把它写到 wire 上（与 0046 的 `opaque` 一样"原样回放、绝不并入
`content`"）。跨回合靠 `ItemKind::Reasoning` 持久化，`HistoryProjection` 挂回
**同一步**的 assistant，但最后只保留给 `tool_calls` 非空的 assistant。

保留范围不是保守估计，是 provider 契约的下界：DeepSeek 思考模式只在"请求以工具
结果结尾"时校验，要求**每一条**带 `tool_calls` 的 assistant 都回传
`reasoning_content`，缺一条整条请求 400（`The reasoning_content in the thinking
mode must be passed back`）。纯文本 assistant 带着它不校验、只是花 token，所以剥掉。

同一步的边界用 `user`（投影的 `pending_reasoning` 在 user item 处清空）和工具结果
（审批续跑的 `last_reasoning_text` 反向扫到 `ToolResult` 就停）划：
推理只属于同一个 turn 的同一步，不跨步、不跨轮借用。

## 代价

- 请求体变大：工具往返的每一轮都把该步的推理再发一遍（DeepSeek 不按
  `reasoning_content` 计费，但它们在上下文窗口里占位，压缩时要算进去）；
- transcript 指纹多覆盖一项：`reasoning` 现在真的上 wire，所以进 `request_digest`。
  旧 transcript 全是 `reasoning: null`，空值不写键，历史指纹逐字节不变；
- 审批续跑要在 API 层回查一次历史拿"被中断那步"的推理，多一次 `load_tail`；
- 投影层多一条"有状态"规则（`pending_reasoning`），比纯 map 更难推理，靠两个
  回归测试守边界（跨轮不借 / 只给 `tool_calls`）。

## 何时重估

- DeepSeek 放宽校验（例如只在最后一条 assistant 上要）：可以只回传最后一步，
  省掉整段历史的 `reasoning_content` 占位；
- provider 开始对 `reasoning_content` 计费，或上下文窗口吃紧到需要按需裁剪：
  改成"仅在请求尾是工具结果时临时拼装"而不是持久化在消息上；
- 出现第二种需要"按步回放但默认不保留"的字段时，把这条规则抽成
  `ProjectionPolicy` 的一个开关，而不是继续加特例。
