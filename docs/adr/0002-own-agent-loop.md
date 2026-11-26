# ADR 0002：自研 agent 循环，不引入任何 agent 框架

- 状态：接受
- 日期：2026-11-26

## 背景

候选：Codex（Rust 应用，非库）、Claude Agent SDK（Python/TS，驱动 CLI）、
langgraph-rust / langchain-rust（社区移植，缺子图与中间件协议）、Rig（provider 层成熟，无编排）。

## 决策

- 循环自己写：调模型 → 跑工具 → 再调模型，约 150 行，状态是 `Vec<Message>`。
- 中间件只有 6 个钩子：`before_turn` / `before_model` / `after_model` / `after_tool` / `after_turn`
  （外加工具层的 `wrap_tool` 语义由 `after_tool` + `Tool` 实现承担）。
- 模型层用 trait 隔离，实现可以换 `rig-core` 或各厂商 SDK，**不换循环**。
- 中断 = 一个 `Flow::Interrupt` + 一行持久化状态，不是框架特性。

## 代价

- 子代理隔离、压缩、上下文注入都要自己实现（但它们本来就要按产品行为重写）。

## 何时重估

若 Anthropic 发布官方 Rust Agent SDK 且我们想复用其 harness，只替换 `Model`/`Engine` 实现即可。
