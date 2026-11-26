# ADR 0007：内部事件与线上事件分成两套

- 状态：接受
- 日期：2026-11-26

## 背景

Codex 把协议分成两层：内部 `Op`/`EventMsg`（面向 agent loop）与对外
`thread/*`、`turn/*`、`item/*`（面向 UI），中间靠 `app-server-protocol` 的
`event_mapping.rs`（611 行）显式映射。

我们原来是**一套**枚举：`roostbot-agent` 直接发 `roostbot-protocol::Event`，
也就是引擎知道"前端帧长什么样"、知道 `KeepAlive` 这种纯传输概念。

## 决策

1. `roostbot-agent` 只发 `AgentEvent`（语义：我起了回合、我调了模型、我跑了工具、我中断了）。
2. 新增 `roostbot-wire` 负责 `AgentEvent + AgentScope → protocol::Event`，
   一个纯函数 + 单测，不依赖 tokio。
3. `lane` 由映射层从 `AgentScope.parent_thread_id` 推导，引擎不知道 lane。
4. `KeepAlive` 留在传输层（`roostbot-api` 的 SSE 适配），引擎不产生它。

依赖方向因此变成：`agent → core`（不再依赖 protocol），
`wire → agent + protocol`，`api → wire + protocol`。

## 代价

- 多一个 crate、多一层间接：改一个事件要动两处（内部枚举 + 映射）。
- 这是**刻意的**：正因为要动两处，才会被迫想"这是引擎的事还是 UI 的事"。

## 什么时候重估

如果前端也换成我们自己的、且不再需要 dsalpha 的帧格式，可以把两套合并成
"item 模型"（Codex 的做法），此时 `roostbot-wire` 就是 item 组装器。
