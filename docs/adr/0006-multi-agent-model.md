# ADR 0006：多 agent 采用"一个 agent 一个 thread"模型

- 状态：接受
- 日期：2026-11-26

## 背景

参考本机 Codex 源码（`codex-rs`）：它的子代理不是父回合里的内联分支，而是一个独立 thread，
通过 `spawn_agent / send_message / wait / close_agent` 四个工具协作，关系记录在 `agent-graph-store`。

## 决策

1. 子代理 = 独立 thread + 独立 run + `Lane::Task(thread_id)` 事件流；不新增事件类型。
2. 协作只有四个动作，参数形状对齐 Codex；**去掉** `model` / `reasoning_effort` / `service_tier` 覆盖。
3. `fork_context` 保留语义（默认 false），实现推迟到有历史存储之后。
4. spawn 图先不要独立 crate：`threads.parent_thread_id` 一列足够。

## 代价

- 子代理的并发上限、配额、跨线程取消都需要 runtime 实现（尚未做）。
- 没有 fork 历史，子代理只能从干净上下文开始——比 Codex 弱，但更便宜、更好控。

## 何时重估

当需要"从任意回合分叉"或"一个子代理挂多个父"时，再引入独立的 spawn 图存储。
