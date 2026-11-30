# ADR 0046：provider 不透明内容（thinking 签名）随消息回放

- 状态：接受
- 日期：2026-11-30

## 结论

`Message` / `ModelResponse` 增加 `opaque: Vec<ProviderOpaqueBlock>`（类型在
`roostbot-core`）。Anthropic 适配器把带签名的 `thinking` / `redacted_thinking`
存进这里，并在下一次请求的 assistant content 里按原下标原样回放；OpenAI 兼容
适配器忽略它。它**绝不并入** `content` / UI 正文。跨回合靠内部
`ItemKind::ProviderOpaque` 持久化，`HistoryProjection` 挂回紧邻的 assistant。
原来的"扩展思考 + 工具循环一律拒绝"改成：只有当续跑工具循环的历史里确实没有
可回放签名时才报 `ModelError::Config`。

## 代价

- 消息 / 模型响应 / item 各多一个可空字段，transcript 指纹多覆盖一项；
- 前端会看到一种新的内部 item（`provider_opaque`），按既有"未知类型忽略"
  处理，不参与渲染；
- 旧历史 / 从非 Anthropic provider 切换过来的工具循环没有签名，仍会明确失败
  （否则上游 400，报错更晚也更难懂）。

## 何时重估

- provider 需要回放的不透明块不再只是 thinking（例如新的签名内容块）：扩
  `ProviderOpaqueBlock`，不要往 `reasoning` / `content` 塞；
- item 模型重做或 provider 原生 block 直接进协议时，可以去掉中间表示；
- 如果 Anthropic 放宽"旧工具回合也必须带签名"，再收窄缺失签名时的守卫。
